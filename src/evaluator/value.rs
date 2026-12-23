use std::borrow::Cow;
use std::ops::{BitAnd, BitOr, BitOrAssign};

use bumpalo::boxed::Box;
use bumpalo::collections::String as BumpString;
use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;

use super::frame::Frame;
use super::functions::FunctionContext;
use crate::parser::ast::{Ast, AstKind, RegexLiteral};
use crate::{Error, Result, Wtf8Slice, Wtf8String};

pub mod impls;
pub mod iterator;
mod json;
pub mod object;
mod range;
pub mod serialize;

use self::range::Range;
use self::serialize::{DumpFormatter, PrettyFormatter, Serializer};
pub use iterator::MemberIterator;
pub use object::{ObjectIter, ObjectKeys, ObjectMap, ObjectValues};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct ArrayFlags(u8);

impl ArrayFlags {
    pub const SEQUENCE: Self = Self(0b0000_0001);
    pub const SINGLETON: Self = Self(0b0000_0010);
    pub const CONS: Self = Self(0b0000_0100);
    pub const WRAPPED: Self = Self(0b0000_1000);
    pub const TUPLE_STREAM: Self = Self(0b0001_0000);

    pub const fn empty() -> Self {
        Self(0)
    }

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
/// Values are all allocated in a Bump arena, making them contiguous in memory and further avoiding
/// heap allocations for every one.
pub enum Value<'a> {
    Undefined,
    Null,
    Number(f64),
    Bool(bool),
    String(Wtf8String<'a>),
    Regex(std::boxed::Box<RegexLiteral>),
    Array(BumpVec<'a, &'a Value<'a>>, ArrayFlags),
    Object(ObjectMap<'a>),
    Range(Range<'a>),
    Lambda {
        ast: Box<'a, Ast>,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    },
    NativeFn {
        name: &'a str,
        arity: usize,
        func: fn(FunctionContext<'a, '_>, &[&'a Value<'a>]) -> Result<&'a Value<'a>>,
    },
    Transformer {
        pattern: std::boxed::Box<Ast>,
        update: std::boxed::Box<Ast>,
        delete: Option<std::boxed::Box<Ast>>,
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

    pub fn number_from_u128(arena: &'a Bump, value: u128) -> Result<&'a mut Value<'a>> {
        let value_f64 = value as f64;
        if value_f64 as u128 != value {
            // number is too large to retain precision
            return Err(Error::d1001(value_f64));
        };
        Ok(arena.alloc(Value::Number(value_f64)))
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
            o.extend(
                map.iter()
                    .map(|(k, v)| (BumpString::from_str_in(k.as_str(), arena), *v)),
            );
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
        arena: &'a Bump,
        node: &Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::Lambda {
            ast: Box::new_in(node.clone(), arena),
            input,
            frame,
        })
    }

    pub fn nativefn(
        arena: &'a Bump,
        name: &str,
        arity: usize,
        func: fn(FunctionContext<'a, '_>, &[&'a Value<'a>]) -> Result<&'a Value<'a>>,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::NativeFn {
            name: arena.alloc_str(name),
            arity,
            func,
        })
    }

    pub(crate) fn nativefn_static(
        arena: &'a Bump,
        name: &'static str,
        arity: usize,
        func: fn(FunctionContext<'a, '_>, &[&'a Value<'a>]) -> Result<&'a Value<'a>>,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::NativeFn { name, arity, func })
    }

    pub fn transformer(
        arena: &'a Bump,
        pattern: &std::boxed::Box<Ast>,
        update: &std::boxed::Box<Ast>,
        delete: &Option<std::boxed::Box<Ast>>,
    ) -> &'a mut Value<'a> {
        arena.alloc(Value::Transformer {
            pattern: pattern.clone(),
            update: update.clone(),
            delete: delete.clone(),
        })
    }

    pub fn range(arena: &'a Bump, start: isize, end: isize) -> &'a mut Value<'a> {
        arena.alloc(Value::Range(Range::new(arena, start, end)))
    }

    pub fn range_from(arena: &'a Bump, range: &'a Range) -> &'a mut Value<'a> {
        arena.alloc(Value::Range(range.clone()))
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

    pub fn is_array_of_strings(&self) -> bool {
        match self {
            Value::Array(ref a, _) => {
                for member in a.iter() {
                    if !member.is_string() {
                        return false;
                    }
                }
                true
            }
            _ => false,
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

    pub fn is_nan(&self) -> bool {
        matches!(*self, Value::Number(n) if n.is_nan())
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
            Value::Lambda { ref ast, .. } => {
                if let AstKind::Lambda { ref args, .. } = ast.kind {
                    args.len()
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

    // TODO(math): Completely unchecked, audit usage
    pub fn as_usize(&self) -> usize {
        match *self {
            Value::Number(n) => n as usize,
            _ => panic!("Not a number"),
        }
    }

    // TODO(math): Completely unchecked, audit usage
    pub fn as_isize(&self) -> isize {
        match *self {
            Value::Number(n) => n as isize,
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

    pub fn remove_entry(&mut self, key: &str) {
        match *self {
            Value::Object(ref mut map) => map.remove(key),
            _ => panic!("Not an object"),
        };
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
                map.insert(BumpString::from_str_in(key, map.allocator()), value);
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
            Self::String(s) => arena.alloc(Value::String(s.clone())),
            Self::Array(a, f) => Value::array_from(arena, a.clone(), *f),
            Self::Object(o) => Value::object_from(o, arena),
            Self::Lambda { ast, input, frame } => Value::lambda(arena, ast, input, *frame),
            Self::NativeFn { name, arity, func } => Value::nativefn(arena, name, *arity, *func),
            Self::Transformer {
                pattern,
                update,
                delete,
            } => Value::transformer(arena, pattern, update, delete),
            Self::Range(range) => Value::range_from(arena, range),
            Self::Regex(regex) => arena.alloc(Value::Regex(regex.clone())),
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
            Value::Array(ref array, _) => arena.alloc(Value::Array(array.clone(), flags)),
            _ => panic!("Not an array"),
        }
    }

    pub fn serialize(&'a self, pretty: bool) -> String {
        if pretty {
            let serializer = Serializer::new(PrettyFormatter::default(), false);
            serializer.serialize(self).expect("Shouldn't fail")
        } else {
            let serializer = Serializer::new(DumpFormatter, false);
            serializer.serialize(self).expect("Shouldn't fail")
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
        let regex = arena.alloc(Value::Regex(Box::new(
            crate::parser::expressions::RegexLiteral::new("abc", false, false).unwrap(),
        )));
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
    fn value_predicates_null_nan_and_array_of_strings() {
        let arena = Bump::new();

        assert!(Value::null(&arena).is_null());
        assert!(!Value::undefined().is_null());
        assert!(!Value::number(&arena, 0).is_null());

        let str_arr = Value::array(&arena, ArrayFlags::empty());
        str_arr.push(Value::string(&arena, "a"));
        str_arr.push(Value::string(&arena, "b"));
        assert!(str_arr.is_array_of_strings());

        let empty_arr = Value::array(&arena, ArrayFlags::empty());
        assert!(empty_arr.is_array_of_strings());

        let mixed_arr = Value::array(&arena, ArrayFlags::empty());
        mixed_arr.push(Value::string(&arena, "a"));
        mixed_arr.push(Value::number(&arena, 1));
        assert!(!mixed_arr.is_array_of_strings());

        assert!(!Value::string(&arena, "a").is_array_of_strings());

        assert!(Value::number(&arena, f64::NAN).is_nan());
        assert!(!Value::number(&arena, 1.0).is_nan());
        assert!(!Value::string(&arena, "NaN").is_nan());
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
        let arena = Bump::new();

        let transformer = crate::JsonAta::new(r#"|$|{"b": 2}|"#, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap();
        assert_eq!(transformer.arity(), 1);

        let mapped_single = crate::JsonAta::new(r#"$map([{"a": 1}], |$|{"b": 2}|)"#, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap();
        assert!(mapped_single.is_object());
        assert_eq!(mapped_single["a"], 1_isize);
        assert_eq!(mapped_single["b"], 2_isize);

        let mapped_multi =
            crate::JsonAta::new(r#"$map([{"a": 1}, {"a": 2}], |$|{"b": 3}|)"#, &arena)
                .unwrap()
                .evaluate(None, None)
                .unwrap();
        assert_eq!(mapped_multi.len(), 2);
        assert_eq!(mapped_multi[0]["a"], 1_isize);
        assert_eq!(mapped_multi[0]["b"], 3_isize);
        assert_eq!(mapped_multi[1]["a"], 2_isize);
        assert_eq!(mapped_multi[1]["b"], 3_isize);
    }

    #[test]
    fn object_remove_entry() {
        let arena = Bump::new();

        let obj = Value::object(&arena);
        obj.insert("a", Value::number(&arena, 1));
        obj.insert("b", Value::number(&arena, 2));
        obj.remove_entry("a");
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
