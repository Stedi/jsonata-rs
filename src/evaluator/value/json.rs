use bumpalo::collections::String as BumpString;
use bumpalo::Bump;
use jiter::{Jiter, Peek};

use super::object::ObjectMap;
use super::{ArrayFlags, Value};
use crate::evaluator::projection::FieldMask;
use crate::{Error, Result};

const MAX_JSON_DEPTH: usize = 128;

#[inline]
fn jiter_err(e: &jiter::JiterError) -> Error {
    Error::InvalidJson(e.to_string())
}

fn parse_jiter_full<'a>(
    arena: &'a Bump,
    jiter: &mut Jiter<'_>,
    peek: Peek,
    depth: usize,
) -> Result<&'a Value<'a>> {
    match peek {
        Peek::Null => {
            jiter.known_null().map_err(|e| jiter_err(&e))?;
            Ok(Value::null(arena))
        }
        Peek::True => {
            jiter.known_bool(peek).map_err(|e| jiter_err(&e))?;
            Ok(Value::bool(true))
        }
        Peek::False => {
            jiter.known_bool(peek).map_err(|e| jiter_err(&e))?;
            Ok(Value::bool(false))
        }
        Peek::String => {
            let s = jiter.known_str().map_err(|e| jiter_err(&e))?;
            Ok(Value::string(arena, s))
        }
        Peek::Array => {
            if depth >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            let array = Value::array_with_capacity(arena, 4, ArrayFlags::empty());
            if let Some(mut elem_peek) = jiter.known_array().map_err(|e| jiter_err(&e))? {
                loop {
                    array.push(parse_jiter_full(arena, jiter, elem_peek, depth + 1)?);
                    match jiter.array_step().map_err(|e| jiter_err(&e))? {
                        Some(next) => elem_peek = next,
                        None => break,
                    }
                }
            }
            Ok(array)
        }
        Peek::Object => {
            if depth >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            let mut object = ObjectMap::with_capacity_in(4, arena);
            if let Some(mut key) = jiter.known_object().map_err(|e| jiter_err(&e))? {
                loop {
                    let key_str = BumpString::from_str_in(key, arena);
                    let val_peek = jiter.peek().map_err(|e| jiter_err(&e))?;
                    let val = parse_jiter_full(arena, jiter, val_peek, depth + 1)?;
                    object.insert(key_str, val);
                    match jiter.next_key().map_err(|e| jiter_err(&e))? {
                        Some(next) => key = next,
                        None => break,
                    }
                }
            }
            Ok(arena.alloc(Value::Object(object)))
        }
        _ => {
            let v = jiter.known_float(peek).map_err(|e| jiter_err(&e))?;
            if !v.is_finite() {
                return Err(Error::InvalidJson(
                    "non-finite floating point number".to_string(),
                ));
            }
            Ok(Value::number(arena, v))
        }
    }
}

fn skip_jiter_known(jiter: &mut Jiter<'_>, peek: Peek, depth: usize) -> Result<()> {
    match peek {
        Peek::Null => jiter.known_null().map_err(|e| jiter_err(&e)),
        Peek::True | Peek::False => {
            jiter.known_bool(peek).map_err(|e| jiter_err(&e))?;
            Ok(())
        }
        Peek::String => {
            jiter.known_bytes().map_err(|e| jiter_err(&e))?;
            Ok(())
        }
        Peek::Array => {
            if depth >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            if let Some(mut elem_peek) = jiter.known_array().map_err(|e| jiter_err(&e))? {
                loop {
                    skip_jiter_known(jiter, elem_peek, depth + 1)?;
                    match jiter.array_step().map_err(|e| jiter_err(&e))? {
                        Some(next) => elem_peek = next,
                        None => break,
                    }
                }
            }
            Ok(())
        }
        Peek::Object => {
            if depth >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            if jiter
                .next_object_bytes()
                .map_err(|e| jiter_err(&e))?
                .is_some()
            {
                loop {
                    let val_peek = jiter.peek().map_err(|e| jiter_err(&e))?;
                    skip_jiter_known(jiter, val_peek, depth + 1)?;
                    if jiter.next_key_bytes().map_err(|e| jiter_err(&e))?.is_none() {
                        break;
                    }
                }
            }
            Ok(())
        }
        _ => {
            let v = jiter.known_float(peek).map_err(|e| jiter_err(&e))?;
            if !v.is_finite() {
                return Err(Error::InvalidJson(
                    "non-finite floating point number".to_string(),
                ));
            }
            Ok(())
        }
    }
}

fn parse_jiter_projected<'a>(
    arena: &'a Bump,
    jiter: &mut Jiter<'_>,
    peek: Peek,
    mask: &FieldMask,
    depth: usize,
) -> Result<&'a Value<'a>> {
    let fields = match mask {
        FieldMask::Full => return parse_jiter_full(arena, jiter, peek, depth),
        FieldMask::Fields(f) => f.as_slice(),
    };

    match peek {
        Peek::Null => {
            jiter.known_null().map_err(|e| jiter_err(&e))?;
            Ok(Value::null(arena))
        }
        Peek::True | Peek::False => {
            let b = jiter.known_bool(peek).map_err(|e| jiter_err(&e))?;
            Ok(Value::bool(b))
        }
        Peek::String => {
            let s = jiter.known_str().map_err(|e| jiter_err(&e))?;
            Ok(Value::string(arena, s))
        }
        Peek::Array => {
            if depth >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            let array = Value::array_with_capacity(arena, 4, ArrayFlags::empty());
            if let Some(mut elem_peek) = jiter.known_array().map_err(|e| jiter_err(&e))? {
                loop {
                    array.push(parse_jiter_projected(
                        arena,
                        jiter,
                        elem_peek,
                        mask,
                        depth + 1,
                    )?);
                    match jiter.array_step().map_err(|e| jiter_err(&e))? {
                        Some(next) => elem_peek = next,
                        None => break,
                    }
                }
            }
            Ok(array)
        }
        Peek::Object => {
            if depth >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            let mut object = ObjectMap::new_in(arena);
            if let Some(mut key) = jiter.known_object().map_err(|e| jiter_err(&e))? {
                loop {
                    if let Some((key_str, child_mask)) =
                        fields.iter().find(|(k, _)| k.as_str() == key)
                    {
                        if object.is_empty() {
                            object.reserve(fields.len());
                        }
                        let val_peek = jiter.peek().map_err(|e| jiter_err(&e))?;
                        let val =
                            parse_jiter_projected(arena, jiter, val_peek, child_mask, depth + 1)?;
                        object.insert(BumpString::from_str_in(key_str, arena), val);
                    } else {
                        let val_peek = jiter.peek().map_err(|e| jiter_err(&e))?;
                        skip_jiter_known(jiter, val_peek, depth + 1)?;
                    }
                    match jiter.next_key().map_err(|e| jiter_err(&e))? {
                        Some(next) => key = next,
                        None => break,
                    }
                }
            }
            Ok(arena.alloc(Value::Object(object)))
        }
        _ => {
            let v = jiter.known_float(peek).map_err(|e| jiter_err(&e))?;
            if !v.is_finite() {
                return Err(Error::InvalidJson(
                    "non-finite floating point number".to_string(),
                ));
            }
            Ok(Value::number(arena, v))
        }
    }
}

impl<'a> Value<'a> {
    /// Parses a JSON string directly into an arena-allocated [`Value`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidJson`] if `input` is not valid JSON, contains trailing
    /// data, exceeds the maximum nesting depth, or contains a non-finite number.
    pub fn from_json_str(arena: &'a Bump, input: &str) -> Result<&'a Value<'a>> {
        let mut jiter = Jiter::new(input.as_bytes());
        let peek = jiter.peek().map_err(|e| jiter_err(&e))?;
        let val = parse_jiter_full(arena, &mut jiter, peek, 0)?;
        jiter.finish().map_err(|e| jiter_err(&e))?;
        Ok(val)
    }

    pub(crate) fn from_json_str_projected(
        arena: &'a Bump,
        input: &str,
        mask: Option<&FieldMask>,
    ) -> Result<&'a Value<'a>> {
        match mask {
            Some(mask) => {
                let mut jiter = Jiter::new(input.as_bytes());
                let peek = jiter.peek().map_err(|e| jiter_err(&e))?;
                let val = parse_jiter_projected(arena, &mut jiter, peek, mask, 0)?;
                jiter.finish().map_err(|e| jiter_err(&e))?;
                Ok(val)
            }
            None => Self::from_json_str(arena, input),
        }
    }

    pub fn from_serde_json(arena: &'a Bump, json_value: &serde_json::Value) -> &'a Value<'a> {
        match json_value {
            serde_json::Value::Null => Value::null(arena),
            serde_json::Value::Bool(b) => Value::bool(*b),
            serde_json::Value::Number(n) => Value::number(arena, n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => Value::string(arena, s),
            serde_json::Value::Array(a) => {
                let array = Value::array_with_capacity(arena, a.len(), ArrayFlags::empty());
                for v in a.iter() {
                    array.push(Value::from_serde_json(arena, v));
                }
                array
            }
            serde_json::Value::Object(o) => {
                let object = Value::object_with_capacity(arena, o.len());
                for (k, v) in o.iter() {
                    object.insert(k, Value::from_serde_json(arena, v));
                }
                object
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_json_str_parses_all_json_types() -> Result<()> {
        let arena = Bump::new();
        let val = Value::from_json_str(
            &arena,
            r#"{"t":true,"f":false,"n":null,"s":"hi","a":[1,2]}"#,
        )?;
        assert!(val.get_entry("t").as_bool());
        assert!(!val.get_entry("f").as_bool());
        assert!(val.get_entry("n").is_null());
        assert_eq!(val.get_entry("s").as_str(), "hi");
        assert_eq!(val.get_entry("a").len(), 2);
        Ok(())
    }

    #[test]
    fn from_json_str_enforces_max_depth_for_arrays_and_objects() {
        let arena = Bump::new();

        let ok_array = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        assert!(Value::from_json_str(&arena, &ok_array).is_ok());

        let deep_array = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH + 1),
            "]".repeat(MAX_JSON_DEPTH + 1)
        );
        assert!(matches!(
            Value::from_json_str(&arena, &deep_array),
            Err(Error::InvalidJson(_))
        ));

        let ok_object = format!(
            "{}1{}",
            r#"{"a":"#.repeat(MAX_JSON_DEPTH),
            "}".repeat(MAX_JSON_DEPTH)
        );
        assert!(Value::from_json_str(&arena, &ok_object).is_ok());

        let deep_object = format!(
            "{}1{}",
            r#"{"a":"#.repeat(MAX_JSON_DEPTH + 1),
            "}".repeat(MAX_JSON_DEPTH + 1)
        );
        assert!(matches!(
            Value::from_json_str(&arena, &deep_object),
            Err(Error::InvalidJson(_))
        ));
    }

    #[test]
    fn from_json_str_rejects_non_finite_numbers() {
        let arena = Bump::new();
        assert!(matches!(
            Value::from_json_str(&arena, "1e500"),
            Err(Error::InvalidJson(_))
        ));
    }
}
