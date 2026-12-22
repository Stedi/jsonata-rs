use std::{
    hash::{Hash, Hasher},
    ops::Index,
};

use rand::RngExt;

use super::{Range, Value, ValueRef};

fn range_eq_array(r: &Range<'_>, a: &[&Value<'_>]) -> bool {
    r.len() == a.len()
        && a.iter()
            .enumerate()
            .all(|(i, elem)| **elem == Value::Number((r.start() + i as isize) as f64))
}

impl<'a, 'b> PartialEq<Value<'b>> for Value<'a> {
    fn eq(&self, other: &Value<'b>) -> bool {
        match (self, other) {
            (Value::Undefined, Value::Undefined) => true,
            (Value::Null, Value::Null) => true,
            (Value::Number(l), Value::Number(r)) => *l == *r,
            (Value::Bool(l), Value::Bool(r)) => *l == *r,
            (Value::String(l), Value::String(r)) => l.as_wtf8() == r.as_wtf8(),
            (Value::Array(l, ..), Value::Array(r, ..)) => {
                l.len() == r.len() && l.iter().zip(r.iter()).all(|(a, b)| **a == **b)
            }
            (Value::Object(l), Value::Object(r)) => *l == *r,
            (Value::Range(l), Value::Range(r)) => *l == *r,
            (Value::Range(r), Value::Array(a, _)) => range_eq_array(r, a),
            (Value::Array(a, _), Value::Range(r)) => range_eq_array(r, a),
            (Value::Regex(l), Value::Regex(r)) => l == r,
            _ => false,
        }
    }
}

impl PartialEq<bool> for Value<'_> {
    fn eq(&self, other: &bool) -> bool {
        match *self {
            Value::Bool(ref b) => *b == *other,
            _ => false,
        }
    }
}

impl PartialEq<usize> for Value<'_> {
    fn eq(&self, other: &usize) -> bool {
        match *self {
            Value::Number(n) => {
                n.is_finite()
                    && n.fract() == 0.0
                    && n >= 0.0
                    && n < (1u128 << usize::BITS) as f64
                    && (n as usize) == *other
            }
            _ => false,
        }
    }
}

impl PartialEq<isize> for Value<'_> {
    fn eq(&self, other: &isize) -> bool {
        match *self {
            Value::Number(n) => {
                n.is_finite()
                    && n.fract() == 0.0
                    && n >= (isize::MIN as f64)
                    && n < (1u128 << (isize::BITS - 1)) as f64
                    && (n as isize) == *other
            }
            _ => false,
        }
    }
}

impl PartialEq<&str> for Value<'_> {
    fn eq(&self, other: &&str) -> bool {
        match self {
            Value::String(ref s) => s == *other,
            _ => false,
        }
    }
}

impl<'a> Index<&str> for Value<'a> {
    type Output = Value<'a>;

    fn index(&self, index: &str) -> &Self::Output {
        match *self {
            Value::Object(..) => self.get_entry(index),
            _ => Value::undefined(),
        }
    }
}

impl<'a> Index<usize> for Value<'a> {
    type Output = Value<'a>;

    fn index(&self, index: usize) -> &Self::Output {
        match *self {
            Value::Array(..) | Value::Range(..) => self.get_member(index),
            _ => Value::undefined(),
        }
    }
}

impl std::fmt::Debug for Value<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Undefined => write!(f, "undefined"),
            Self::Null => write!(f, "null"),
            Self::Number(n) => n.fmt(f),
            Self::Bool(b) => b.fmt(f),
            Self::String(s) => s.fmt(f),
            Self::Array(a, _) => a.fmt(f),
            Self::Object(o) => o.fmt(f),
            Self::Regex(r) => write!(f, "<regex({:?})>", r),
            Self::Lambda { .. } => write!(f, "<lambda>"),
            Self::NativeFn { .. } => write!(f, "<nativefn>"),
            Self::Transformer { .. } => write!(f, "<transformer>"),
            Self::RegexNext { .. } => write!(f, "<regex-next>"),
            Self::Range(r) => write!(f, "<range({},{})>", r.start(), r.end()),
        }
    }
}

impl std::fmt::Display for Value<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Regex(r) => write!(f, "<regex({:?})>", r),
            _ => write!(f, "{:#?}", self),
        }
    }
}

impl Hash for Value<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Value::Undefined => 0.hash(state),
            Value::Null => 1.hash(state),
            Value::Number(n) => {
                let normalized = if *n == 0.0 { 0.0 } else { *n };
                normalized.to_bits().hash(state);
            }
            Value::Bool(b) => b.hash(state),
            Value::String(s) => s.hash(state),
            Value::Array(a, _) => {
                a.len().hash(state);
                for elem in a.iter() {
                    elem.hash(state);
                }
            }
            Value::Object(map) => {
                let mut keys_sorted = map.keys().collect::<Vec<_>>();
                keys_sorted.sort();

                for key in keys_sorted {
                    key.hash(state);
                    map.get(key).hash(state);
                }
            }
            Value::Regex(r) => r.hash(state),
            Value::Range(r) => {
                r.len().hash(state);
                for i in 0..r.len() {
                    Value::Number((r.start() + i as isize) as f64).hash(state);
                }
            }
            Value::Lambda { .. } => generate_random_hash(state),
            Value::NativeFn { name, .. } => name.hash(state),
            Value::Transformer { .. } | Value::RegexNext { .. } => generate_random_hash(state),
        }
    }
}

impl Eq for Value<'_> {}

impl std::fmt::Debug for ValueRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Display for ValueRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl Hash for ValueRef<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<'b> PartialEq<ValueRef<'b>> for ValueRef<'_> {
    fn eq(&self, other: &ValueRef<'b>) -> bool {
        *self.0 == *other.0
    }
}

impl Eq for ValueRef<'_> {}

impl PartialEq<bool> for ValueRef<'_> {
    fn eq(&self, other: &bool) -> bool {
        *self.0 == *other
    }
}

impl PartialEq<&str> for ValueRef<'_> {
    fn eq(&self, other: &&str) -> bool {
        *self.0 == *other
    }
}

impl PartialEq<u64> for ValueRef<'_> {
    fn eq(&self, other: &u64) -> bool {
        self.as_u64() == Some(*other)
    }
}

impl PartialEq<i64> for ValueRef<'_> {
    fn eq(&self, other: &i64) -> bool {
        self.as_i64() == Some(*other)
    }
}

fn generate_random_hash<H: Hasher>(state: &mut H) {
    let random_number: u64 = rand::rng().random();
    random_number.hash(state);
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    use bumpalo::Bump;

    use super::super::ArrayFlags;
    use super::*;

    fn hash_of(v: &Value<'_>) -> u64 {
        let mut h = DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    }

    #[test]
    fn hash_normalizes_negative_zero() {
        let arena = Bump::new();
        let pos_zero = Value::number(&arena, 0.0);
        let neg_zero = Value::number(&arena, -0.0);
        assert_eq!(pos_zero, neg_zero);
        assert_eq!(hash_of(pos_zero), hash_of(neg_zero));

        let obj_pos = Value::object(&arena);
        obj_pos.insert("a", pos_zero);
        let obj_neg = Value::object(&arena);
        obj_neg.insert("a", neg_zero);
        assert_eq!(obj_pos, obj_neg);
        assert_eq!(hash_of(obj_pos), hash_of(obj_neg));

        let one = Value::number(&arena, 1.0);
        assert_ne!(hash_of(pos_zero), hash_of(one));
        assert_ne!(
            hash_of(Value::range(&arena, 1, 3)),
            hash_of(Value::range(&arena, 1, 4))
        );
    }

    #[test]
    fn partial_eq_usize_is_exact() {
        let arena = Bump::new();
        assert_eq!(*Value::number(&arena, 0.0), 0_usize);
        assert_eq!(*Value::number(&arena, -0.0), 0_usize);
        assert_eq!(*Value::number(&arena, 42.0), 42_usize);
        assert_ne!(*Value::number(&arena, 1.9), 1_usize);
        assert_ne!(*Value::number(&arena, -5.0), 0_usize);
        assert_ne!(*Value::number(&arena, f64::NAN), 0_usize);
        assert_ne!(*Value::number(&arena, f64::INFINITY), usize::MAX);
        assert_ne!(*Value::number(&arena, f64::NEG_INFINITY), 0_usize);
        assert_ne!(*Value::number(&arena, 1e30), usize::MAX);
        assert_ne!(
            *Value::number(&arena, (1u128 << usize::BITS) as f64),
            usize::MAX
        );
        #[cfg(target_pointer_width = "64")]
        {
            let two_53: usize = 1 << 53;
            assert_eq!(*Value::number(&arena, two_53 as f64), two_53);
            assert_ne!(*Value::number(&arena, two_53 as f64), two_53 + 1);
        }
    }

    #[test]
    fn partial_eq_isize_is_exact() {
        let arena = Bump::new();
        assert_eq!(*Value::number(&arena, 0.0), 0_isize);
        assert_eq!(*Value::number(&arena, -0.0), 0_isize);
        assert_eq!(*Value::number(&arena, -42.0), -42_isize);
        assert_eq!(*Value::number(&arena, isize::MIN as f64), isize::MIN);
        assert_ne!(*Value::number(&arena, 1.9), 1_isize);
        assert_ne!(*Value::number(&arena, -1.9), -1_isize);
        assert_ne!(*Value::number(&arena, f64::NAN), 0_isize);
        assert_ne!(*Value::number(&arena, f64::INFINITY), isize::MAX);
        assert_ne!(*Value::number(&arena, f64::NEG_INFINITY), isize::MIN);
        assert_ne!(
            *Value::number(&arena, (1u128 << (isize::BITS - 1)) as f64),
            isize::MAX
        );
        assert_ne!(
            *Value::number(&arena, (isize::MIN as f64) * 2.0),
            isize::MIN
        );
        #[cfg(target_pointer_width = "64")]
        {
            let two_53: isize = 1 << 53;
            assert_eq!(*Value::number(&arena, two_53 as f64), two_53);
            assert_ne!(*Value::number(&arena, two_53 as f64), two_53 + 1);
            assert_eq!(*Value::number(&arena, (-two_53) as f64), -two_53);
            assert_ne!(*Value::number(&arena, (-two_53) as f64), -two_53 - 1);
        }
    }

    #[test]
    fn range_equals_and_hashes_like_array() {
        let arena = Bump::new();
        let range = Value::range(&arena, 1, 3);
        let arr = Value::array(&arena, ArrayFlags::empty());
        arr.push(Value::number(&arena, 1.0));
        arr.push(Value::number(&arena, 2.0));
        arr.push(Value::number(&arena, 3.0));

        assert_eq!(range, arr);
        assert_eq!(arr, range);
        assert_eq!(hash_of(range), hash_of(arr));

        let shorter = Value::array(&arena, ArrayFlags::empty());
        shorter.push(Value::number(&arena, 1.0));
        shorter.push(Value::number(&arena, 2.0));
        assert_ne!(range, shorter);
        assert_ne!(shorter, range);

        let different = Value::array(&arena, ArrayFlags::empty());
        different.push(Value::number(&arena, 1.0));
        different.push(Value::number(&arena, 2.0));
        different.push(Value::string(&arena, "3"));
        assert_ne!(range, different);
        assert_ne!(different, range);

        let zero_range = Value::range(&arena, 0, 0);
        let neg_zero_arr = Value::array(&arena, ArrayFlags::empty());
        neg_zero_arr.push(Value::number(&arena, -0.0));
        assert_eq!(zero_range, neg_zero_arr);
        assert_eq!(hash_of(zero_range), hash_of(neg_zero_arr));
    }

    #[test]
    fn hash_distinguishes_values_and_is_consistent_for_equal_values() {
        let arena = Bump::new();
        assert_eq!(
            hash_of(Value::number(&arena, 1.0)),
            hash_of(Value::number(&arena, 1.0))
        );
        assert_ne!(
            hash_of(Value::number(&arena, 1.0)),
            hash_of(Value::number(&arena, 2.0))
        );
        assert_ne!(
            hash_of(Value::string(&arena, "a")),
            hash_of(Value::string(&arena, "b"))
        );
        assert_eq!(format!("{:?}", Value::number(&arena, 1.0)), "1.0");
        let mut ctx = crate::Context::new();
        let expr = crate::Expression::parse(r#"(/a/("abac")).next"#).unwrap();
        let next_fn = ctx.evaluate_empty(&expr).unwrap();
        assert_eq!(format!("{:?}", next_fn), "<regex-next>");

        // Direct cross-arena Value::Range equality and inequality.
        let arena2 = Bump::new();
        assert_eq!(Value::range(&arena, 1, 3), Value::range(&arena2, 1, 3));
        assert_ne!(Value::range(&arena, 1, 3), Value::range(&arena2, 1, 4));
    }

    #[test]
    fn value_ref_partial_eq_u64_and_i64() {
        let arena = Bump::new();
        let n = ValueRef(Value::number(&arena, 42.0));
        let neg = ValueRef(Value::number(&arena, -7.0));
        let frac = ValueRef(Value::number(&arena, 1.5));
        let s = ValueRef(Value::string(&arena, "42"));

        assert_eq!(n, 42_u64);
        assert_ne!(n, 41_u64);
        assert_ne!(neg, 0_u64);
        assert_ne!(frac, 1_u64);
        assert_ne!(s, 42_u64);

        assert_eq!(n, 42_i64);
        assert_ne!(n, 41_i64);
        assert_eq!(neg, -7_i64);
        assert_ne!(neg, 7_i64);
        assert_ne!(frac, 1_i64);
        assert_ne!(s, 42_i64);
    }
}
