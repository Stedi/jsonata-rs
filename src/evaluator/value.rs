use std::borrow::Cow;
use std::ops::{BitAnd, BitOr, BitOrAssign};

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;

use super::frame::Frame;
use super::functions::{BuiltinFn, UserFn};
use crate::parser::ast::{Ast, AstKind, RegexLiteral};
use crate::wtf8::{Wtf8Slice, Wtf8String};
use crate::{Arena, Error, Result};

pub mod impls;
pub mod iterator;
pub(crate) mod json;
pub mod object;
mod range;
pub mod serialize;

use self::range::Range;
use self::serialize::{DumpFormatter, PrettyFormatter, Serializer};
pub(crate) use iterator::MemberIterator;
pub use iterator::{ValueEntries, ValueMembers};
pub(crate) use json::{DirectPlan, DirectResult};
pub(crate) use object::{ObjectIter, ObjectMap};

#[derive(Clone, Copy)]
pub(crate) enum NativeFunc<'a> {
    Builtin(BuiltinFn<'a>),
    User(&'a UserFn),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub(crate) struct ArrayFlags(u8);

impl ArrayFlags {
    pub const SEQUENCE: Self = Self(0b0000_0001);
    pub const SINGLETON: Self = Self(0b0000_0010);
    pub const CONS: Self = Self(0b0000_0100);
    pub const WRAPPED: Self = Self(0b0000_1000);
    pub const TUPLE_STREAM: Self = Self(0b0001_0000);

    pub const fn empty() -> Self {
        Self(0)
    }

    #[cfg(test)]
    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOr for ArrayFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitOrAssign for ArrayFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for ArrayFlags {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

pub const UNDEFINED: Value = Value::Undefined;
pub const NULL: Value = Value::Null;
pub const TRUE: Value = Value::Bool(true);
pub const FALSE: Value = Value::Bool(false);

const SMALL_INT_MIN: i32 = -16;
const SMALL_INT_MAX: i32 = 512;
const SMALL_INT_COUNT: usize = (SMALL_INT_MAX - SMALL_INT_MIN + 1) as usize;

struct SyncSmallInts([Value<'static>; SMALL_INT_COUNT]);
// SAFETY: Every element is strictly immutable `Value::Number(f64)` with no interior mutability.
unsafe impl Sync for SyncSmallInts {}

static SMALL_INTS: SyncSmallInts = {
    let mut arr: [std::mem::MaybeUninit<Value<'static>>; SMALL_INT_COUNT] =
        [const { std::mem::MaybeUninit::uninit() }; SMALL_INT_COUNT];
    let mut i = 0;
    while i < SMALL_INT_COUNT {
        #[expect(
            clippy::indexing_slicing,
            reason = "i is strictly bounded by SMALL_INT_COUNT in const init loop"
        )]
        {
            arr[i] = std::mem::MaybeUninit::new(Value::Number((SMALL_INT_MIN + i as i32) as f64));
        }
        i += 1;
    }
    // SAFETY: Every element of `arr` has been initialized to `Value::Number`.
    SyncSmallInts(unsafe {
        std::mem::transmute::<
            [std::mem::MaybeUninit<Value<'static>>; SMALL_INT_COUNT],
            [Value<'static>; SMALL_INT_COUNT],
        >(arr)
    })
};

/// The core value type for input, output and evaluation.
///
/// There's a lot of lifetimes here to avoid
/// cloning any part of the input that should be kept in the output, avoiding heap allocations for
/// every Value, and allowing structural sharing.
///
/// Values use the bump allocator in [`Arena`]. Callable values borrow their
/// syntax trees and compiled regexes so resetting or dropping the arena releases them.
pub(crate) enum Value<'a> {
    Undefined,
    Null,
    Number(f64),
    Bool(bool),
    String(Wtf8String<'a>),
    Regex(&'a RegexLiteral),
    Array(BumpVec<'a, &'a Value<'a>>, ArrayFlags),
    Object(ObjectMap<'a>),
    Range(Range<'a>),
    Lambda {
        ast: &'a Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    },
    NativeFn {
        name: &'a str,
        arity: usize,
        func: NativeFunc<'a>,
    },
    Transformer {
        pattern: &'a Ast,
        update: &'a Ast,
        delete: Option<&'a Ast>,
    },
    RegexNext {
        regex: &'a RegexLiteral,
        text: &'a str,
        offset: usize,
    },
}

#[allow(clippy::mut_from_ref)]
impl<'a> Value<'a> {
    pub fn undefined() -> &'a Value<'a> {
        // SAFETY: The UNDEFINED const is Value<'static>, it doesn't reference any other Values,
        // and there's no Drop implementation, so there shouldn't be an issue casting it to Value<'a>.
        unsafe { std::mem::transmute::<&Value<'static>, &'a Value<'a>>(&UNDEFINED) }
    }

    pub fn null(arena: &'a Bump) -> &'a mut Value<'a> {
        arena.alloc(Value::Null)
    }

    #[inline]
    pub(crate) fn null_ref() -> &'a Value<'a> {
        // SAFETY: `NULL` is `Value::Null` with no lifetime-bound data and no `Drop`.
        unsafe { std::mem::transmute::<&Value<'static>, &'a Value<'a>>(&NULL) }
    }

    pub fn bool(value: bool) -> &'a Value<'a> {
        if value {
            unsafe { std::mem::transmute::<&Value<'static>, &'a Value<'a>>(&TRUE) }
        } else {
            unsafe { std::mem::transmute::<&Value<'static>, &'a Value<'a>>(&FALSE) }
        }
    }

    pub fn number(arena: &'a Bump, value: impl Into<f64>) -> &'a mut Value<'a> {
        arena.alloc(Value::Number(value.into()))
    }

    #[inline]
    pub(crate) fn number_ref(arena: &'a Bump, value: impl Into<f64>) -> &'a Value<'a> {
        let n = value.into();
        if n >= (SMALL_INT_MIN as f64)
            && n <= (SMALL_INT_MAX as f64)
            && n.fract() == 0.0
            && (n != 0.0 || n.is_sign_positive())
        {
            let idx = (n as i32 - SMALL_INT_MIN) as usize;
            if let Some(slot) = SMALL_INTS.0.get(idx) {
                // SAFETY: `slot` is a static immutable `Value::Number`.
                return unsafe { std::mem::transmute::<&Value<'static>, &'a Value<'a>>(slot) };
            }
        }
        arena.alloc(Value::Number(n))
    }
    pub fn string(arena: &'a Bump, value: &str) -> &'a mut Value<'a> {
        arena.alloc(Value::String(Wtf8String::from_str_in(value, arena)))
    }

    pub fn string_wtf8(arena: &'a Bump, value: Wtf8Slice<'_>) -> &'a mut Value<'a> {
        arena.alloc(Value::String(Wtf8String::from_wtf8_in(value, arena)))
    }

    pub fn array(arena: &'a Bump, flags: ArrayFlags) -> &'a mut Value<'a> {
        let v = BumpVec::new_in(arena);
        arena.alloc(Value::Array(v, flags))
    }

    pub fn array_from(
        arena: &'a Bump,
        arr: BumpVec<'a, &'a Value<'a>>,
        flags: ArrayFlags,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::Array(arr, flags))
    }

    pub fn array_with_capacity(
        arena: &'a Bump,
        capacity: usize,
        flags: ArrayFlags,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::Array(
            BumpVec::with_capacity_in(capacity, arena),
            flags,
        ))
    }

    pub fn object(arena: &'a Bump) -> &'a mut Value<'a> {
        arena.alloc(Value::Object(ObjectMap::new_in(arena)))
    }

    pub fn object_from(map: &ObjectMap<'a>, arena: &'a Bump) -> &'a mut Value<'a> {
        let result = Value::object_with_capacity(arena, map.len());
        if let Value::Object(o) = result {
            o.extend(map.iter().map(|(k, &v)| (k, v)));
        }
        result
    }

    pub fn object_with_capacity(arena: &'a Bump, capacity: usize) -> &'a mut Value<'a> {
        arena.alloc(Value::Object(ObjectMap::with_capacity_in(capacity, arena)))
    }

    #[inline]
    pub(crate) fn object_from_map(arena: &'a Bump, map: ObjectMap<'a>) -> &'a mut Value<'a> {
        arena.alloc(Value::Object(map))
    }

    pub fn lambda(
        arena: &'a Arena,
        node: &Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::Lambda {
            ast: arena.store_ast(node),
            input,
            frame,
        })
    }

    pub(crate) fn nativefn_static(
        arena: &'a Bump,
        name: &'static str,
        arity: usize,
        func: BuiltinFn<'a>,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::NativeFn {
            name,
            arity,
            func: NativeFunc::Builtin(func),
        })
    }

    pub(crate) fn nativefn_user(
        arena: &'a Bump,
        name: &str,
        arity: usize,
        func: &'a UserFn,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::NativeFn {
            name: arena.alloc_str(name),
            arity,
            func: NativeFunc::User(func),
        })
    }

    pub fn transformer(
        arena: &'a Arena,
        pattern: &Ast,
        update: &Ast,
        delete: Option<&Ast>,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::Transformer {
            pattern: arena.store_ast(pattern),
            update: arena.store_ast(update),
            delete: delete.map(|node| arena.store_ast(node)),
        })
    }

    pub fn range(arena: &'a Bump, start: isize, end: isize) -> &'a mut Value<'a> {
        arena.alloc(Value::Range(Range::new(arena, start, end)))
    }

    pub fn range_from(arena: &'a Bump, range: &'a Range) -> &'a mut Value<'a> {
        Value::range(arena, range.start(), range.end())
    }

    pub fn is_undefined(&self) -> bool {
        matches!(*self, Value::Undefined)
    }

    pub fn is_null(&self) -> bool {
        matches!(*self, Value::Null)
    }

    pub fn is_bool(&self) -> bool {
        matches!(&self, Value::Bool(..))
    }

    pub fn is_number(&self) -> bool {
        matches!(&self, Value::Number(..))
    }

    pub fn is_integer(&self) -> bool {
        match self {
            Value::Number(n) => match n.classify() {
                std::num::FpCategory::Nan
                | std::num::FpCategory::Infinite
                | std::num::FpCategory::Subnormal => false,
                _ => {
                    let mantissa = n.trunc();
                    n - mantissa == 0.0
                }
            },
            _ => false,
        }
    }

    pub fn is_array_of_valid_numbers(&self) -> Result<bool> {
        match self {
            Value::Array(ref a, _) => {
                for member in a.iter() {
                    if !member.is_valid_number()? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Value::Range(_) => Ok(true),
            _ => Ok(false),
        }
    }

    pub fn is_valid_number(&self) -> Result<bool> {
        match self {
            Value::Number(n) => {
                if n.is_nan() {
                    Ok(false)
                } else if n.is_infinite() {
                    Err(Error::d1001(*n))
                } else {
                    Ok(true)
                }
            }
            _ => Ok(false),
        }
    }

    pub fn is_finite(&self) -> bool {
        match self {
            Value::Number(n) => n.is_finite(),
            _ => false,
        }
    }

    pub fn is_string(&self) -> bool {
        matches!(*self, Value::String(..))
    }

    pub fn is_array(&self) -> bool {
        matches!(*self, Value::Array(..) | Value::Range(..))
    }

    pub fn is_object(&self) -> bool {
        matches!(*self, Value::Object(..))
    }

    pub fn is_function(&self) -> bool {
        matches!(
            *self,
            Value::Lambda { .. }
                | Value::NativeFn { .. }
                | Value::Transformer { .. }
                | Value::Regex(..)
                | Value::RegexNext { .. }
        )
    }

    pub fn is_truthy(&'a self) -> bool {
        match *self {
            Value::Undefined => false,
            Value::Null => false,
            Value::Number(n) => !n.is_nan() && n != 0.0,
            Value::Bool(ref b) => *b,
            Value::String(ref s) => !s.is_empty(),
            Value::Array(ref a, _) => match a.len() {
                0 => false,
                1 => self.get_member(0).is_truthy(),
                _ => {
                    for item in self.members() {
                        if item.is_truthy() {
                            return true;
                        }
                    }
                    false
                }
            },
            Value::Object(ref o) => !o.is_empty(),
            Value::Regex(_)
            | Value::Lambda { .. }
            | Value::NativeFn { .. }
            | Value::Transformer { .. }
            | Value::RegexNext { .. } => false,
            Value::Range(ref r) => !r.is_empty() && !(r.len() == 1 && r.start() == 0),
        }
    }

    /// Evaluates JSONata truthiness while validating that numeric values are finite (`D1001`).
    pub(crate) fn is_truthy_checked(&'a self) -> Result<bool> {
        match *self {
            Value::Undefined | Value::Null => Ok(false),
            Value::Number(n) => Ok(self.is_valid_number()? && n != 0.0),
            Value::Bool(b) => Ok(b),
            Value::String(ref s) => Ok(!s.is_empty()),
            Value::Array(..) => {
                let mut truthy = false;
                for item in self.members() {
                    if item.is_truthy_checked()? {
                        truthy = true;
                    }
                }
                Ok(truthy)
            }
            Value::Object(ref o) => Ok(!o.is_empty()),
            Value::Regex(_)
            | Value::Lambda { .. }
            | Value::NativeFn { .. }
            | Value::Transformer { .. }
            | Value::RegexNext { .. } => Ok(false),
            Value::Range(ref r) => Ok(!r.is_empty() && !(r.len() == 1 && r.start() == 0)),
        }
    }

    pub fn get_member(&self, index: usize) -> &'a Value<'a> {
        match *self {
            Value::Array(ref array, _) => {
                array.get(index).copied().unwrap_or_else(Value::undefined)
            }
            Value::Range(ref range) => range.nth(index).unwrap_or_else(Value::undefined),
            _ => panic!("Not an array"),
        }
    }

    pub fn members(&'a self) -> MemberIterator<'a> {
        match self {
            Value::Array(..) | Value::Range(..) => MemberIterator::new(self),
            _ => panic!("Not an array"),
        }
    }

    /// Returns an iterator over key-value entries in insertion order.
    ///
    /// # Panics
    ///
    /// Panics if `self` is not a [`Value::Object`].
    pub fn entries(&self) -> ObjectIter<'_, 'a> {
        match self {
            Value::Object(map) => map.iter(),
            _ => panic!("Not an object"),
        }
    }

    pub fn arity(&self) -> usize {
        match *self {
            Value::Lambda { ast, .. } => {
                if let AstKind::Lambda(ref lambda) = ast.kind {
                    lambda.args.len()
                } else {
                    panic!("Not a lambda function")
                }
            }
            Value::NativeFn { arity, .. } => arity,
            Value::Transformer { .. } | Value::Regex(..) => 1,
            Value::RegexNext { .. } => 0,
            _ => panic!("Not a function"),
        }
    }

    pub fn as_bool(&self) -> bool {
        match *self {
            Value::Bool(ref b) => *b,
            _ => panic!("Not a bool"),
        }
    }

    pub fn as_f64(&self) -> f64 {
        match *self {
            Value::Number(n) => n,
            _ => panic!("Not a number"),
        }
    }

    pub fn as_str(&self) -> Cow<'_, str> {
        match *self {
            Value::String(ref s) => s.to_string_lossy(),
            _ => panic!("Not a string"),
        }
    }

    pub fn len(&self) -> usize {
        match *self {
            Value::Array(ref array, _) => array.len(),
            Value::Range(ref range) => range.len(),
            _ => panic!("Not an array"),
        }
    }

    pub fn is_empty(&self) -> bool {
        match *self {
            Value::Array(ref array, _) => array.is_empty(),
            Value::Range(ref range) => range.is_empty(),
            _ => panic!("Not an array"),
        }
    }

    pub fn get_entry(&self, key: &str) -> &'a Value<'a> {
        match *self {
            Value::Object(ref map) => match map.get(key) {
                Some(value) => value,
                None => Value::undefined(),
            },
            _ => panic!("Not an object"),
        }
    }

    pub fn push(&mut self, value: &'a Value<'a>) {
        match *self {
            Value::Array(ref mut array, _) => array.push(value),
            _ => panic!("Not an array"),
        }
    }

    pub fn insert(&mut self, key: &str, value: &'a Value<'a>) {
        match *self {
            Value::Object(ref mut map) => {
                let key = map.allocator().alloc_str(key);
                map.insert(key, value);
            }
            _ => panic!("Not an object"),
        }
    }

    pub fn remove(&mut self, key: &str) {
        match *self {
            Value::Object(ref mut map) => map.remove(key),
            _ => panic!("Not an object"),
        };
    }

    pub fn flatten(&'a self, arena: &'a Bump) -> &'a mut Value<'a> {
        let flattened = Self::array(arena, ArrayFlags::empty());
        self._flatten(flattened)
    }

    fn _flatten(&'a self, flattened: &'a mut Value<'a>) -> &'a mut Value<'a> {
        let mut flattened = flattened;

        if self.is_array() {
            for member in self.members() {
                flattened = member._flatten(flattened);
            }
        } else {
            flattened.push(self)
        }

        flattened
    }

    pub fn wrap_in_array(
        arena: &'a Bump,
        value: &'a Value<'a>,
        flags: ArrayFlags,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::Array(bumpalo::vec![in arena; value], flags))
    }

    pub fn wrap_in_array_if_needed(
        arena: &'a Bump,
        value: &'a Value<'a>,
        flags: ArrayFlags,
    ) -> &'a Value<'a> {
        if value.is_array() {
            value
        } else {
            Value::wrap_in_array(arena, value, flags)
        }
    }

    pub(crate) fn unwrap_wrapped(&'a self) -> &'a Value<'a> {
        if let Value::Array(array, flags) = self {
            if flags.contains(ArrayFlags::WRAPPED) {
                return array.first().copied().unwrap_or(self);
            }
        }
        self
    }

    pub fn get_flags(&self) -> ArrayFlags {
        match self {
            Value::Array(_, flags) => *flags,
            Value::Range(_) => ArrayFlags::empty(),
            _ => panic!("Not an array"),
        }
    }

    pub fn has_flags(&self, check_flags: ArrayFlags) -> bool {
        match self {
            Value::Array(_, flags) => flags.contains(check_flags),
            _ => false,
        }
    }

    pub fn clone(&'a self, arena: &'a Bump) -> &'a mut Value<'a> {
        match self {
            Self::Undefined => arena.alloc(Value::Undefined),
            Self::Null => Value::null(arena),
            Self::Number(n) => Value::number(arena, *n),
            Self::Bool(b) => arena.alloc(Value::Bool(*b)),
            Self::String(s) => Value::string_wtf8(arena, s.as_wtf8()),
            Self::Array(_, flags) => self.clone_array_with_flags(arena, *flags),
            Self::Object(o) => Value::object_from(o, arena),
            Self::Lambda { ast, input, frame } => arena.alloc(Value::Lambda {
                ast,
                input,
                frame: *frame,
            }),
            Self::NativeFn { name, arity, func } => arena.alloc(Value::NativeFn {
                name: arena.alloc_str(name),
                arity: *arity,
                func: *func,
            }),
            Self::Transformer {
                pattern,
                update,
                delete,
            } => arena.alloc(Value::Transformer {
                pattern,
                update,
                delete: *delete,
            }),
            Self::Range(range) => Value::range_from(arena, range),
            Self::Regex(regex) => arena.alloc(Value::Regex(regex)),
            Self::RegexNext {
                regex,
                text,
                offset,
            } => arena.alloc(Value::RegexNext {
                regex,
                text,
                offset: *offset,
            }),
        }
    }

    pub fn clone_array_with_flags(&self, arena: &'a Bump, flags: ArrayFlags) -> &'a mut Value<'a> {
        match *self {
            // The source may be a persistent binding. Keep temporary copies
            // in the evaluation arena so reset reclaims their backing storage.
            Value::Array(ref array, _) => Value::array_from(
                arena,
                BumpVec::from_iter_in(array.iter().copied(), arena),
                flags,
            ),
            _ => panic!("Not an array"),
        }
    }

    pub fn serialize(&'a self, pretty: bool) -> String {
        match self {
            Value::Undefined => return String::new(),
            Value::Null => return "null".to_owned(),
            Value::Bool(true) => return "true".to_owned(),
            Value::Bool(false) => return "false".to_owned(),
            Value::Number(n) => return serialize::serialize_number_json(*n),
            _ => {}
        }
        if pretty {
            let serializer = Serializer::new(PrettyFormatter::default(), false);
            serializer.serialize(self).expect("Shouldn't fail")
        } else {
            let serializer = Serializer::new(DumpFormatter, false);
            serializer.serialize(self).expect("Shouldn't fail")
        }
    }

    pub(crate) fn serialize_to_writer<W: std::io::Write>(
        &'a self,
        writer: &mut W,
        pretty: bool,
    ) -> std::io::Result<()> {
        if pretty {
            Serializer::new(PrettyFormatter::default(), false).serialize_to_writer(self, writer)
        } else {
            Serializer::new(DumpFormatter, false).serialize_to_writer(self, writer)
        }
    }

    // TODO: I don't have a good way to make modifications to values right now, so here's this absolutely
    // no good, very bad, shouldn't exist reference transmuter :(
    //
    // This only exists for object transfomers, which specifically reach into existing values to make
    // changes by updating and removing keys.
    //
    // Need to think up another way, but the whole evaluation pipeline is based on the immutability of Value,
    // so something needs to give.
    #[allow(invalid_reference_casting)]
    pub fn __very_unsafe_make_mut(&'a self) -> &'a mut Value<'a> {
        unsafe {
            let const_ptr = self as *const Value<'a>;
            let mut_ptr = const_ptr as *mut Value<'a>;
            &mut *mut_ptr
        }
    }
}

const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;

/// Structured view of a [`ValueRef`] for exhaustive pattern matching.
#[derive(Debug)]
pub enum ValueKind<'a> {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(Wtf8Slice<'a>),
    Array(ValueMembers<'a>),
    Object(ValueEntries<'a>),
    Function,
}

/// Read-only view of a JSONata value tied to an evaluation [`Context`](crate::Context).
///
/// Equality follows JSONata semantics. For example, lambdas and NaN compare
/// unequal even to themselves, so this type implements only [`PartialEq`].
#[derive(Clone, Copy)]
pub struct ValueRef<'a>(pub(crate) &'a Value<'a>);

impl<'a> ValueRef<'a> {
    /// Returns a structured [`ValueKind`] view of this value for exhaustive pattern matching.
    #[must_use]
    pub fn kind(self) -> ValueKind<'a> {
        match self.0 {
            Value::Undefined => ValueKind::Undefined,
            Value::Null => ValueKind::Null,
            Value::Bool(b) => ValueKind::Bool(*b),
            Value::Number(n) => ValueKind::Number(*n),
            Value::String(s) => ValueKind::String(s.as_wtf8()),
            Value::Array(..) | Value::Range(..) => ValueKind::Array(self.members()),
            Value::Object(..) => ValueKind::Object(self.entries()),
            Value::Lambda { .. }
            | Value::NativeFn { .. }
            | Value::Transformer { .. }
            | Value::Regex(..)
            | Value::RegexNext { .. } => ValueKind::Function,
        }
    }

    /// Returns `true` if this value is JSONata `undefined`.
    #[must_use]
    pub fn is_undefined(self) -> bool {
        self.0.is_undefined()
    }

    /// Returns `true` if this value is JSON `null`.
    #[must_use]
    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// Returns `true` if this value is a boolean.
    #[must_use]
    pub fn is_bool(self) -> bool {
        self.0.is_bool()
    }

    /// Returns `true` if this value is a number.
    #[must_use]
    pub fn is_number(self) -> bool {
        self.0.is_number()
    }

    /// Returns `true` if this value is a finite number with no fractional part.
    #[must_use]
    pub fn is_integer(self) -> bool {
        self.0.is_integer()
    }

    /// Returns `true` if this value is a string.
    #[must_use]
    pub fn is_string(self) -> bool {
        self.0.is_string()
    }

    /// Returns `true` if this value is an array (including lazy ranges).
    #[must_use]
    pub fn is_array(self) -> bool {
        self.0.is_array()
    }

    /// Returns `true` if this value is an object.
    #[must_use]
    pub fn is_object(self) -> bool {
        self.0.is_object()
    }

    /// Returns `true` if this value is a callable function, transformer, or regex matcher.
    #[must_use]
    pub fn is_function(self) -> bool {
        self.0.is_function()
    }

    /// Applies JSONata's boolean coercion, treating undefined as false.
    ///
    /// # Errors
    ///
    /// Returns `D1001` for infinity, including infinity in an array.
    pub fn is_truthy(self) -> Result<bool> {
        self.0.is_truthy_checked()
    }

    /// Returns the boolean value if this value is a boolean.
    #[must_use]
    pub fn as_bool(self) -> Option<bool> {
        match self.0 {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns the numeric value if this value is a number.
    #[must_use]
    pub fn as_f64(self) -> Option<f64> {
        match self.0 {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Returns the numeric value as `u64` if this value is an exact non-negative integer in range.
    #[must_use]
    pub fn as_u64(self) -> Option<u64> {
        match self.0 {
            Value::Number(n) if n.fract() == 0.0 && (0.0..TWO_POW_64).contains(n) => {
                Some(*n as u64)
            }
            _ => None,
        }
    }

    /// Returns the numeric value as `i64` if this value is an exact integer in range.
    #[must_use]
    pub fn as_i64(self) -> Option<i64> {
        match self.0 {
            Value::Number(n) if n.fract() == 0.0 && ((i64::MIN as f64)..TWO_POW_63).contains(n) => {
                Some(*n as i64)
            }
            _ => None,
        }
    }

    /// Returns the string slice if this value is a valid UTF-8 string.
    ///
    /// Returns `None` for non-strings or strings containing lone UTF-16 surrogates.
    /// Use [`ValueRef::as_wtf8`] or [`ValueRef::as_str_lossy`] to inspect strings that
    /// may contain lone surrogates.
    #[must_use]
    pub fn as_str(self) -> Option<&'a str> {
        match self.0 {
            Value::String(s) => s.as_str(),
            _ => None,
        }
    }

    /// Returns the WTF-8 string slice if this value is a string (preserving lone UTF-16 surrogates).
    #[must_use]
    pub fn as_wtf8(self) -> Option<Wtf8Slice<'a>> {
        match self.0 {
            Value::String(s) => Some(s.as_wtf8()),
            _ => None,
        }
    }

    /// Returns the string with any lone UTF-16 surrogates replaced by `U+FFFD`, if this value is a string.
    #[must_use]
    pub fn as_str_lossy(self) -> Option<Cow<'a, str>> {
        match self.0 {
            Value::String(s) => Some(s.to_string_lossy()),
            _ => None,
        }
    }

    /// Returns the number of elements in an array/range or entries in an object, or `0` otherwise.
    #[must_use]
    pub fn len(self) -> usize {
        match self.0 {
            Value::Array(arr, _) => arr.len(),
            Value::Range(range) => range.len(),
            Value::Object(map) => map.len(),
            _ => 0,
        }
    }

    /// Returns `true` if this value has length `0` (including non-collections).
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Looks up a field on an object, returning `None` for missing keys or non-objects.
    #[must_use]
    pub fn get(self, key: &str) -> Option<ValueRef<'a>> {
        match self.0 {
            Value::Object(map) => map.get(key).map(|v| ValueRef(v)),
            _ => None,
        }
    }

    /// Looks up an element by index on an array or range, returning `None` if out of bounds or not an array.
    #[must_use]
    pub fn get_index(self, index: usize) -> Option<ValueRef<'a>> {
        match self.0 {
            Value::Array(arr, _) => arr.get(index).copied().map(ValueRef),
            Value::Range(range) => range.nth(index).map(ValueRef),
            _ => None,
        }
    }

    /// Returns an iterator over the elements of an array or range, or an empty iterator otherwise.
    #[must_use]
    pub fn members(self) -> ValueMembers<'a> {
        ValueMembers::new(self.0)
    }

    /// Returns an iterator over key-value entries of an object in insertion order, or an empty iterator otherwise.
    #[must_use]
    pub fn entries(self) -> ValueEntries<'a> {
        ValueEntries::new(self.0)
    }

    /// Serializes this value to compact JSON, returning `None` for `undefined`.
    /// Undefined fields are omitted and undefined array members become `null`.
    #[must_use]
    pub fn to_json(self) -> Option<String> {
        if self.0.is_undefined() {
            None
        } else {
            Some(self.0.serialize(false))
        }
    }

    /// Like [`Self::to_json`], with pretty-printed output.
    #[must_use]
    pub fn to_json_pretty(self) -> Option<String> {
        if self.0.is_undefined() {
            None
        } else {
            Some(self.0.serialize(true))
        }
    }

    /// Streams this value as compact JSON into `writer`.
    ///
    /// Returns `Ok(false)` without writing anything when this value is `undefined`.
    ///
    /// # Errors
    ///
    /// Returns any I/O error reported by `writer`.
    pub fn write_json(self, writer: &mut impl std::io::Write) -> std::io::Result<bool> {
        if self.0.is_undefined() {
            Ok(false)
        } else {
            self.0.serialize_to_writer(writer, false)?;
            Ok(true)
        }
    }

    /// Like [`Self::write_json`], with pretty-printed output.
    ///
    /// # Errors
    ///
    /// Returns any I/O error reported by `writer`.
    pub fn write_json_pretty(self, writer: &mut impl std::io::Write) -> std::io::Result<bool> {
        if self.0.is_undefined() {
            Ok(false)
        } else {
            self.0.serialize_to_writer(writer, true)?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use super::{ArrayFlags, Value};

    #[test]
    fn unwrap_wrapped_returns_inner_only_for_non_empty_wrapped_arrays() {
        let arena = Bump::new();
        let num = Value::number(&arena, 42.0);
        assert_eq!(num.unwrap_wrapped(), num);

        let plain = Value::wrap_in_array(&arena, num, ArrayFlags::empty());
        assert_eq!(plain.unwrap_wrapped(), plain);

        let wrapped = Value::wrap_in_array(&arena, num, ArrayFlags::WRAPPED);
        assert_eq!(wrapped.unwrap_wrapped(), num);

        let empty_wrapped = Value::array(&arena, ArrayFlags::WRAPPED);
        assert_eq!(empty_wrapped.unwrap_wrapped(), empty_wrapped);
    }

    #[test]
    fn truthiness_of_nan_and_ranges() {
        let arena = Bump::new();
        assert!(!Value::number(&arena, f64::NAN).is_truthy());
        assert!(!Value::number(&arena, 0.0).is_truthy());
        assert!(!Value::number(&arena, -0.0).is_truthy());
        assert!(Value::number(&arena, 1.0).is_truthy());
        assert!(!Value::range(&arena, 0, 0).is_truthy());
        assert!(Value::range(&arena, 1, 1).is_truthy());
        assert!(Value::range(&arena, -1, -1).is_truthy());
        assert!(Value::range(&arena, 0, 1).is_truthy());
        assert!(Value::range(&arena, -1, 0).is_truthy());
        let literal = crate::parser::expressions::RegexLiteral::new("abc", false, false).unwrap();
        let regex = arena.alloc(Value::Regex(&literal));
        assert!(!regex.is_truthy());
        assert!(!regex.is_truthy_checked().unwrap());
    }

    #[test]
    fn range_flags_and_valid_numbers() {
        let arena = Bump::new();
        let range = Value::range(&arena, 1, 3);
        assert_eq!(range.get_flags(), ArrayFlags::empty());
        assert!(range.is_array_of_valid_numbers().unwrap());
    }

    #[test]
    fn value_predicate_null() {
        let arena = Bump::new();

        assert!(Value::null(&arena).is_null());
        assert!(!Value::undefined().is_null());
        assert!(!Value::number(&arena, 0).is_null());

        // Scalar fast paths avoid allocating a 1 KiB Serializer buffer.
        assert!(Value::undefined().serialize(false).capacity() <= 32);
        assert!(Value::null(&arena).serialize(false).capacity() <= 32);
        assert!(Value::bool(true).serialize(false).capacity() <= 32);
        assert!(Value::bool(false).serialize(false).capacity() <= 32);
        assert!(Value::number(&arena, 42.5).serialize(false).capacity() <= 32);
    }

    #[test]
    fn truthiness_of_objects() {
        let arena = Bump::new();

        let empty_obj = Value::object(&arena);
        assert!(!empty_obj.is_truthy());

        let non_empty_obj = Value::object(&arena);
        non_empty_obj.insert("a", Value::number(&arena, 1));
        assert!(non_empty_obj.is_truthy());
    }

    #[test]
    fn range_members_len_and_indexing() {
        let arena = Bump::new();

        let range = Value::range(&arena, 10, 12);
        assert!(range.is_truthy());
        assert!(!range.is_empty());
        assert_eq!(range.len(), 3);
        assert_eq!(*range.get_member(0), 10_isize);
        assert_eq!(*range.get_member(2), 12_isize);
        assert!(range.get_member(3).is_undefined());
        assert_eq!(range[1], 11_isize);
        assert!(range[5].is_undefined());
    }

    #[test]
    fn transformer_arity_and_map() {
        let arena = crate::Arena::new();
        let transformer_ast = crate::parser::parse(r#"|$|{"b": 2}|"#).unwrap();
        let evaluator = crate::evaluator::Evaluator::new(&arena, Value::undefined(), None, None);
        let frame = crate::evaluator::frame::Frame::new_in(&arena);
        let transformer = evaluator
            .evaluate(&transformer_ast, Value::undefined(), &frame)
            .unwrap();
        assert_eq!(transformer.arity(), 1);

        let mut ctx = crate::Context::new();
        let single_expr = crate::Expression::parse(r#"$map([{"a": 1}], |$|{"b": 2}|)"#).unwrap();
        let mapped_single = ctx.evaluate_empty(&single_expr).unwrap();
        assert!(mapped_single.is_object());
        assert_eq!(mapped_single.get("a").unwrap(), 1_i64);
        assert_eq!(mapped_single.get("b").unwrap(), 2_i64);

        let multi_expr =
            crate::Expression::parse(r#"$map([{"a": 1}, {"a": 2}], |$|{"b": 3}|)"#).unwrap();
        let mapped_multi = ctx.evaluate_empty(&multi_expr).unwrap();
        assert_eq!(mapped_multi.len(), 2);
        assert_eq!(mapped_multi.get_index(0).unwrap().get("a").unwrap(), 1_i64);
        assert_eq!(mapped_multi.get_index(0).unwrap().get("b").unwrap(), 3_i64);
        assert_eq!(mapped_multi.get_index(1).unwrap().get("a").unwrap(), 2_i64);
        assert_eq!(mapped_multi.get_index(1).unwrap().get("b").unwrap(), 3_i64);
    }

    #[test]
    fn object_remove() {
        let arena = Bump::new();

        let obj = Value::object(&arena);
        obj.insert("a", Value::number(&arena, 1));
        obj.insert("b", Value::number(&arena, 2));
        obj.remove("a");
        assert!(obj.get_entry("a").is_undefined());
        assert_eq!(*obj.get_entry("b"), 2_isize);
    }

    #[test]
    fn partial_eq_str() {
        let arena = Bump::new();

        assert_eq!(*Value::string(&arena, "hello"), "hello");
        assert_ne!(*Value::string(&arena, "hello"), "world");
        assert_ne!(*Value::number(&arena, 1), "1");
        assert_ne!(*Value::undefined(), "");
    }

    #[test]
    fn array_flags_bit_operations() {
        let mut flags = ArrayFlags::empty();
        assert_eq!(flags.bits(), 0);
        assert!(flags.contains(ArrayFlags::empty()));
        assert!(!flags.contains(ArrayFlags::SEQUENCE));

        flags |= ArrayFlags::SEQUENCE;
        assert_eq!(flags.bits(), 0b0000_0001);
        let combined = flags | ArrayFlags::SINGLETON;
        assert_eq!(combined.bits(), 0b0000_0011);
        assert_eq!(combined, ArrayFlags::SEQUENCE.union(ArrayFlags::SINGLETON));
        assert!(combined.contains(ArrayFlags::SEQUENCE));
        assert!(combined.contains(ArrayFlags::SINGLETON));
        assert!(!combined.contains(ArrayFlags::CONS));
        assert_eq!(combined & ArrayFlags::SINGLETON, ArrayFlags::SINGLETON);
        assert_eq!(combined & ArrayFlags::WRAPPED, ArrayFlags::empty());
    }

    #[test]
    fn value_ref_predicates_ranges_and_integer_bounds() {
        let arena = Bump::new();
        let undef = super::ValueRef(Value::undefined());
        let null = super::ValueRef(Value::null(&arena));
        let b = super::ValueRef(Value::bool(false));
        let num = super::ValueRef(Value::number(&arena, 1.0));
        let s = super::ValueRef(Value::string(&arena, "x"));
        let obj = super::ValueRef(Value::object(&arena));
        let range = super::ValueRef(Value::range(&arena, 10, 12));

        // Negative predicate checks so `-> true` mutants cannot survive.
        assert!(undef.is_undefined() && !null.is_undefined());
        assert!(null.is_null() && !undef.is_null());
        assert!(b.is_bool() && !num.is_bool());
        assert!(num.is_number() && !s.is_number());
        assert!(s.is_string() && !num.is_string());
        assert!(obj.is_object() && !num.is_object());
        assert!(!num.is_function());

        // Range len and get_index directly on Value::Range.
        assert!(range.is_array());
        assert_eq!(range.len(), 3);
        assert_eq!(
            range.get_index(0).and_then(super::ValueRef::as_i64),
            Some(10)
        );
        assert_eq!(
            range.get_index(2).and_then(super::ValueRef::as_i64),
            Some(12)
        );
        assert_eq!(range.get_index(3), None);

        // Exact integer upper/lower bounds for as_u64 / as_i64.
        assert_eq!(
            super::ValueRef(Value::number(&arena, 0.0)).as_u64(),
            Some(0)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, -0.0)).as_u64(),
            Some(0)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, 42.0)).as_u64(),
            Some(42)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, super::TWO_POW_64.next_down())).as_u64(),
            Some(18_446_744_073_709_549_568)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, super::TWO_POW_64)).as_u64(),
            None
        );
        assert_eq!(super::ValueRef(Value::number(&arena, -1.0)).as_u64(), None);
        assert_eq!(super::ValueRef(Value::number(&arena, 1.5)).as_u64(), None);
        assert_eq!(
            super::ValueRef(Value::number(&arena, f64::NAN)).as_u64(),
            None
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, f64::INFINITY)).as_u64(),
            None
        );
        assert_eq!(s.as_u64(), None);

        assert_eq!(
            super::ValueRef(Value::number(&arena, 0.0)).as_i64(),
            Some(0)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, -0.0)).as_i64(),
            Some(0)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, i64::MIN as f64)).as_i64(),
            Some(i64::MIN)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, (i64::MIN as f64).next_down())).as_i64(),
            None
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, super::TWO_POW_63.next_down())).as_i64(),
            Some(9_223_372_036_854_774_784)
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, super::TWO_POW_63)).as_i64(),
            None
        );
        assert_eq!(super::ValueRef(Value::number(&arena, 1.5)).as_i64(), None);
        assert_eq!(
            super::ValueRef(Value::number(&arena, f64::NAN)).as_i64(),
            None
        );
        assert_eq!(
            super::ValueRef(Value::number(&arena, f64::NEG_INFINITY)).as_i64(),
            None
        );
        assert_eq!(s.as_i64(), None);
    }

    #[test]
    fn value_ref_kind_covers_all_variants() {
        use super::{ValueKind, ValueRef};

        let arena = Bump::new();
        assert!(matches!(
            ValueRef(Value::undefined()).kind(),
            ValueKind::Undefined
        ));
        assert!(matches!(
            ValueRef(Value::null(&arena)).kind(),
            ValueKind::Null
        ));
        assert!(matches!(
            ValueRef(Value::bool(true)).kind(),
            ValueKind::Bool(true)
        ));
        assert!(matches!(
            ValueRef(Value::bool(false)).kind(),
            ValueKind::Bool(false)
        ));
        assert!(matches!(
            ValueRef(Value::number(&arena, 3.5)).kind(),
            ValueKind::Number(n) if n == 3.5
        ));
        assert!(matches!(
            ValueRef(Value::string(&arena, "hello")).kind(),
            ValueKind::String(s) if s.as_str() == Some("hello")
        ));

        let arr = Value::array(&arena, ArrayFlags::empty());
        arr.push(Value::number(&arena, 7.0));
        match ValueRef(arr).kind() {
            ValueKind::Array(members) => {
                let vals: Vec<Option<i64>> = members.map(ValueRef::as_i64).collect();
                assert_eq!(vals, vec![Some(7)]);
            }
            other => panic!("expected Array, got {other:?}"),
        }

        match ValueRef(Value::range(&arena, 2, 4)).kind() {
            ValueKind::Array(members) => {
                let vals: Vec<Option<i64>> = members.map(ValueRef::as_i64).collect();
                assert_eq!(vals, vec![Some(2), Some(3), Some(4)]);
            }
            other => panic!("expected Array for range, got {other:?}"),
        }

        let obj = Value::object(&arena);
        obj.insert("k", Value::number(&arena, 9.0));
        match ValueRef(obj).kind() {
            ValueKind::Object(entries) => {
                let pairs: Vec<(&str, Option<i64>)> =
                    entries.map(|(k, v)| (k, v.as_i64())).collect();
                assert_eq!(pairs, vec![("k", Some(9))]);
            }
            other => panic!("expected Object, got {other:?}"),
        }

        // All callable variants map to ValueKind::Function.
        let mut ctx = crate::Context::new();
        for expr_src in [
            "function($x){$x}",
            "$sum",
            r#"|$|{"a": 1}|"#,
            "/abc/",
            r#"(/a/("aba")).next"#,
        ] {
            let expr = crate::Expression::parse(expr_src).unwrap();
            let val = ctx.evaluate_empty(&expr).unwrap();
            assert!(
                matches!(val.kind(), ValueKind::Function),
                "expected Function for {expr_src}, got {:?}",
                val.kind()
            );
        }
    }

    #[test]
    fn small_int_pool_boundaries_and_negative_zero() {
        let arena = Bump::new();
        for n in [super::SMALL_INT_MIN, -1, 0, 1, super::SMALL_INT_MAX] {
            let a = Value::number_ref(&arena, f64::from(n));
            let b = Value::number_ref(&arena, f64::from(n));
            assert_eq!(a.as_f64(), f64::from(n));
            assert!(a.as_f64().is_sign_positive() || n < 0);
            assert!(std::ptr::eq(a, b), "expected pooled ref for {n}");
        }
        for n in [
            f64::from(super::SMALL_INT_MIN - 1),
            f64::from(super::SMALL_INT_MAX + 1),
            0.5,
            -0.5,
        ] {
            let a = Value::number_ref(&arena, n);
            let b = Value::number_ref(&arena, n);
            assert_eq!(a.as_f64(), n);
            assert!(!std::ptr::eq(a, b), "expected unpooled ref for {n}");
        }
        let neg_zero = Value::number_ref(&arena, -0.0_f64);
        let pos_zero = Value::number_ref(&arena, 0.0_f64);
        assert!(neg_zero.as_f64().is_sign_negative());
        assert!(pos_zero.as_f64().is_sign_positive());
        assert!(!std::ptr::eq(neg_zero, pos_zero));
    }
}
