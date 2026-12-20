use bumpalo::collections::String as BumpString;
use bumpalo::Bump;
use hashbrown::HashMap;
use jiter::{Jiter, Peek};

use super::{ArrayFlags, Value};
use crate::{Error, Result};

const MAX_JSON_DEPTH: usize = 128;

#[inline]
fn jiter_err(e: jiter::JiterError) -> Error {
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
            jiter.known_null().map_err(jiter_err)?;
            Ok(Value::null(arena))
        }
        Peek::True => {
            jiter.known_bool(peek).map_err(jiter_err)?;
            Ok(Value::bool(true))
        }
        Peek::False => {
            jiter.known_bool(peek).map_err(jiter_err)?;
            Ok(Value::bool(false))
        }
        Peek::String => {
            let s = jiter.known_str().map_err(jiter_err)?;
            Ok(Value::string(arena, s))
        }
        Peek::Array => {
            if depth >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            let array = Value::array_with_capacity(arena, 4, ArrayFlags::empty());
            if let Some(mut elem_peek) = jiter.known_array().map_err(jiter_err)? {
                loop {
                    array.push(parse_jiter_full(arena, jiter, elem_peek, depth + 1)?);
                    match jiter.array_step().map_err(jiter_err)? {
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
            let mut object = HashMap::with_capacity_in(4, arena);
            if let Some(mut key) = jiter.known_object().map_err(jiter_err)? {
                loop {
                    let key_str = BumpString::from_str_in(key, arena);
                    let val_peek = jiter.peek().map_err(jiter_err)?;
                    let val = parse_jiter_full(arena, jiter, val_peek, depth + 1)?;
                    object.insert(key_str, val);
                    match jiter.next_key().map_err(jiter_err)? {
                        Some(next) => key = next,
                        None => break,
                    }
                }
            }
            Ok(arena.alloc(Value::Object(object)))
        }
        _ => {
            let v = jiter.known_float(peek).map_err(jiter_err)?;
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
    pub fn from_json_str(arena: &'a Bump, input: &str) -> Result<&'a Value<'a>> {
        let mut jiter = Jiter::new(input.as_bytes());
        let peek = jiter.peek().map_err(jiter_err)?;
        let val = parse_jiter_full(arena, &mut jiter, peek, 0)?;
        jiter.finish().map_err(jiter_err)?;
        Ok(val)
    }

    pub fn from_serde_json(arena: &'a Bump, json_value: &serde_json::Value) -> &'a Value<'a> {
        match json_value {
            serde_json::Value::Null => Value::null(arena),
            serde_json::Value::Bool(b) => Value::bool(*b),
            serde_json::Value::Number(n) => Value::number(arena, n.as_f64().unwrap()),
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
