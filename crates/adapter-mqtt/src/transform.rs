//! The fixed set of transforms between an MQTT value and a typed attribute value, and their
//! inverses for `set` messages.
//!
//! A mapping may name one of these per item (combinations below). Inbound, a payload goes
//! through: `path` (or the `val` unwrapping), then `map`, then `factor` or `scale`, then
//! `invert`, then rounding and clamping to the attribute's range. Outbound, the same steps run
//! backwards, so that a `set` carries the value in the source's own terms.
//!
//! | Transform | Attribute type | Meaning |
//! |---|---|---|
//! | `path` | any | A JSON pointer into the payload (`/state/on`); replaces the `val` unwrapping |
//! | `map` | any | Payload text to attribute value (`{ "ON" = true }`), case-insensitive; the inverse publishes the key |
//! | `factor` | number | Attribute value = payload × factor (`100` turns degrees into hundredths) |
//! | `scale` | number | `[min, max]` of the payload mapped linearly onto the attribute's range |
//! | `invert` | boolean, or number with `scale` | Negates a boolean; reverses the direction of a scale |
//!
//! `map` excludes `factor` and `scale`; `factor` excludes `scale`. Everything else that does not
//! fit the attribute's type is a configuration error, reported by [`Transform::validate`].
//!
//! Some values are one of a few words: what a window covering is told to do (`open`, `close`,
//! `stop`), whether it moves, or the mode of a thermostat. Such a [choice](ValueType::Choice) takes `path` and `map` only;
//! the `map` names the source's own words (`{ OPEN = "open" }`), and without one the words are
//! read and published as they are.

use core::fmt;

use matter_rs_engine::Value;
use serde_json::Value as Json;

use crate::payload;

/// The integer width of an attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntKind {
    /// A signed 8-bit attribute.
    I8,
    /// An unsigned 8-bit attribute.
    U8,
    /// An unsigned 16-bit attribute.
    U16,
    /// A signed 16-bit attribute.
    I16,
}

/// One word of a [choice](ValueType::Choice) and the attribute value it stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    /// The word, lower case.
    pub name: &'static str,
    /// The attribute value.
    pub value: u8,
}

/// The type of a mappable attribute: what a payload must become.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    /// One of a few words, each standing for an 8-bit attribute value. Words are matched
    /// case-insensitively.
    Choice(&'static [Choice]),
    /// A boolean attribute.
    Bool,
    /// An integer attribute with its range; `nullable` attributes take null for "no value".
    Integer {
        /// The width.
        kind: IntKind,
        /// The smallest valid value.
        min: i64,
        /// The largest valid value.
        max: i64,
        /// Whether null is a valid value.
        nullable: bool,
    },
}

impl ValueType {
    /// Whether null (and an empty payload) is a valid value.
    #[must_use]
    pub const fn is_nullable(self) -> bool {
        match self {
            Self::Bool | Self::Choice(_) => false,
            Self::Integer { nullable, .. } => nullable,
        }
    }

    /// The range of an integer type; `None` for a boolean.
    #[must_use]
    pub const fn range(self) -> Option<(i64, i64)> {
        match self {
            Self::Bool | Self::Choice(_) => None,
            Self::Integer { min, max, .. } => Some((min, max)),
        }
    }

    /// The word of a choice that stands for `value`; `None` for other types and for a value
    /// no word stands for.
    #[must_use]
    pub fn word_of(self, value: &Value) -> Option<&'static str> {
        let Self::Choice(choices) = self else {
            return None;
        };
        let value = u8::try_from(value.clone()).ok()?;
        choices
            .iter()
            .find(|choice| choice.value == value)
            .map(|choice| choice.name)
    }

    /// The attribute value of a choice's word in a JSON value; `None` for other types, for a
    /// value that is no text and for a word the choice does not have.
    fn choose(self, json: &Json) -> Option<Value> {
        self.choice_in(json).map(|choice| Value::U8(choice.value))
    }

    /// The word of a choice that a JSON value names, in whatever case it is written: what a
    /// `map` entry or a fixed `value` of the configuration stands for. `None` for other
    /// types, for a value that is no text and for a word the choice does not have.
    #[must_use]
    pub fn word_in(self, json: &Json) -> Option<&'static str> {
        self.choice_in(json).map(|choice| choice.name)
    }

    fn choice_in(self, json: &Json) -> Option<&'static Choice> {
        let Self::Choice(choices) = self else {
            return None;
        };
        let text = json.as_str()?;
        choices
            .iter()
            .find(|choice| choice.name.eq_ignore_ascii_case(text.trim()))
    }

    /// The words of a choice as a list for messages: `` `open`, `close` or `stop` ``.
    fn words(self) -> String {
        let Self::Choice(choices) = self else {
            return String::new();
        };
        let mut out = String::new();
        for (index, choice) in choices.iter().enumerate() {
            if index > 0 {
                out.push_str(if index + 1 == choices.len() {
                    " or "
                } else {
                    ", "
                });
            }
            out.push('`');
            out.push_str(choice.name);
            out.push('`');
        }
        out
    }

    /// An attribute value from a number: rounded half away from zero and clamped to the range.
    /// A choice has no numbers: it gives the value of its first word.
    #[must_use]
    pub fn integer(self, number: f64) -> Value {
        let (kind, min, max) = match self {
            Self::Bool => return Value::Bool(number != 0.0),
            Self::Choice(choices) => {
                return Value::U8(choices.first().map_or(0, |choice| choice.value));
            }
            Self::Integer { kind, min, max, .. } => (kind, min, max),
        };
        let rounded = number.round().clamp(min as f64, max as f64);
        // Within `min..=max`, which fits the attribute's width by construction.
        #[allow(clippy::cast_possible_truncation)]
        let n = rounded as i64;
        match kind {
            IntKind::I8 => Value::I8(i8::try_from(n).unwrap_or(i8::MAX)),
            IntKind::U8 => Value::U8(u8::try_from(n).unwrap_or(u8::MAX)),
            IntKind::U16 => Value::U16(u16::try_from(n).unwrap_or(u16::MAX)),
            IntKind::I16 => Value::I16(i16::try_from(n).unwrap_or(i16::MAX)),
        }
    }

    /// The number of an attribute value of this type; `None` for null or a mismatch.
    ///
    /// A device may send a number in any width. A 64-bit one counts when it fits 32 bits,
    /// far beyond what any item holds.
    #[must_use]
    pub fn number_of(self, value: &Value) -> Option<f64> {
        match value {
            Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            Value::U8(n) => Some(f64::from(*n)),
            Value::U16(n) => Some(f64::from(*n)),
            Value::I16(n) => Some(f64::from(*n)),
            Value::U32(n) => Some(f64::from(*n)),
            Value::I32(n) => Some(f64::from(*n)),
            Value::I8(n) => Some(f64::from(*n)),
            Value::U64(n) => u32::try_from(*n).ok().map(f64::from),
            Value::I64(n) => i32::try_from(*n).ok().map(f64::from),
            _ => None,
        }
    }

    /// A fixed value from the configuration (`value = ...`) as an attribute value.
    ///
    /// # Errors
    ///
    /// A message when the value does not fit the type.
    pub fn constant(self, json: &Json) -> Result<Value, String> {
        match self {
            Self::Bool => payload::to_bool(json)
                .map(Value::Bool)
                .ok_or_else(|| String::from("must be a boolean")),
            Self::Choice(_) => self
                .choose(json)
                .ok_or_else(|| format!("must be {}", self.words())),
            Self::Integer {
                min, max, nullable, ..
            } => {
                if json.is_null() {
                    return if nullable {
                        Ok(Value::Null)
                    } else {
                        Err(String::from("must not be null"))
                    };
                }
                let number =
                    payload::to_f64(json).ok_or_else(|| String::from("must be a number"))?;
                if number.fract() != 0.0 || number < min as f64 || number > max as f64 {
                    return Err(format!("must be an integer from {min} to {max}"));
                }
                Ok(self.integer(number))
            }
        }
    }
}

impl fmt::Display for ValueType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool => f.write_str("a boolean"),
            Self::Choice(_) => write!(f, "one of {}", self.words()),
            Self::Integer {
                min, max, nullable, ..
            } => {
                write!(f, "an integer from {min} to {max}")?;
                if *nullable {
                    f.write_str(" or null")?;
                }
                Ok(())
            }
        }
    }
}

/// The payload range of a `scale` transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scale {
    /// The payload value that maps onto the attribute's minimum (or maximum with `invert`).
    pub min: f64,
    /// The payload value that maps onto the attribute's maximum (or minimum with `invert`).
    pub max: f64,
}

/// The transforms of one item; see the [module](self) documentation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transform {
    /// A JSON pointer into the payload.
    pub path: Option<String>,
    /// Payload text to attribute value, in configuration order.
    pub map: Vec<(String, Json)>,
    /// Attribute value = payload × factor.
    pub factor: Option<f64>,
    /// The payload range mapped onto the attribute's range.
    pub scale: Option<Scale>,
    /// Negate a boolean, or reverse the direction of the scale.
    pub invert: bool,
}

/// Why an inbound payload produced no attribute value. Logged at debug level: a payload the
/// mapping does not understand is normal operation, not an error of the adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rejected {
    /// The payload is empty and the attribute is not nullable.
    Empty,
    /// The JSON pointer names nothing in the payload.
    MissingPath,
    /// The value is null and the attribute is not nullable.
    Null,
    /// The value is not a boolean in any accepted spelling.
    NotBoolean,
    /// The value is not a number in any accepted spelling.
    NotNumber,
    /// The value matches no key of the `map`.
    Unmapped,
    /// The value is none of the words of the attribute.
    NotAWord,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty payload for an attribute that cannot be null",
            Self::MissingPath => "the JSON pointer names nothing in the payload",
            Self::Null => "null for an attribute that cannot be null",
            Self::NotBoolean => "not a boolean",
            Self::NotNumber => "not a number",
            Self::Unmapped => "no entry of `map` matches",
            Self::NotAWord => "not one of the attribute's words",
        })
    }
}

impl Transform {
    /// Checks that the transforms fit the attribute's type and each other.
    ///
    /// # Errors
    ///
    /// A message that names the offending key, for the configuration report.
    pub fn validate(&self, ty: ValueType) -> Result<(), String> {
        if let Some(path) = &self.path
            && !(path.is_empty() || path.starts_with('/'))
        {
            return Err(String::from(
                "`path` must be a JSON pointer starting with `/`, for example `/state/on`",
            ));
        }
        if !self.map.is_empty() && (self.factor.is_some() || self.scale.is_some()) {
            return Err(String::from(
                "`map` cannot be combined with `factor` or `scale`",
            ));
        }
        if self.factor.is_some() && self.scale.is_some() {
            return Err(String::from("`factor` and `scale` exclude each other"));
        }
        for (key, value) in &self.map {
            if key.is_empty() {
                return Err(String::from("`map` keys must not be empty"));
            }
            ty.constant(value)
                .map_err(|reason| format!("`map` value of `{key}` {reason}"))?;
        }
        match ty {
            ValueType::Bool | ValueType::Choice(_) => {
                if self.factor.is_some() {
                    return Err(String::from("`factor` needs a numeric attribute"));
                }
                if self.scale.is_some() {
                    return Err(String::from("`scale` needs a numeric attribute"));
                }
                if self.invert && ty != ValueType::Bool {
                    return Err(String::from(
                        "`invert` needs a boolean attribute, or a numeric one whose scale it reverses",
                    ));
                }
            }
            ValueType::Integer { .. } => {
                if let Some(factor) = self.factor
                    && !(factor.is_finite() && factor != 0.0)
                {
                    return Err(String::from(
                        "`factor` must be a finite number other than 0",
                    ));
                }
                if let Some(scale) = self.scale
                    && !(scale.min.is_finite() && scale.max.is_finite() && scale.min != scale.max)
                {
                    return Err(String::from(
                        "`scale` needs two different finite numbers, `[min, max]`",
                    ));
                }
                if self.invert && self.scale.is_none() {
                    return Err(String::from(
                        "`invert` on a numeric attribute needs a `scale` whose direction it reverses",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Turns a payload into an attribute value of type `ty`; `None` is an empty payload.
    ///
    /// # Errors
    ///
    /// [`Rejected`] when the payload carries no value of that type.
    pub fn inbound(&self, ty: ValueType, payload: Option<Json>) -> Result<Value, Rejected> {
        let Some(payload) = payload else {
            return if ty.is_nullable() {
                Ok(Value::Null)
            } else {
                Err(Rejected::Empty)
            };
        };
        let value = match &self.path {
            Some(pointer) => payload
                .pointer(pointer)
                .cloned()
                .ok_or(Rejected::MissingPath)?,
            None => payload::unwrap_val(payload),
        };
        if value.is_null() {
            return if ty.is_nullable() {
                Ok(Value::Null)
            } else {
                Err(Rejected::Null)
            };
        }
        let value = if self.map.is_empty() {
            value
        } else {
            let text = payload::scalar_text(&value).ok_or(Rejected::Unmapped)?;
            self.map
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(&text))
                .map(|(_, mapped)| mapped.clone())
                .ok_or(Rejected::Unmapped)?
        };
        match ty {
            ValueType::Bool => {
                let flag = payload::to_bool(&value).ok_or(Rejected::NotBoolean)?;
                Ok(Value::Bool(flag ^ self.invert))
            }
            ValueType::Choice(_) => ty.choose(&value).ok_or(Rejected::NotAWord),
            ValueType::Integer { min, max, .. } => {
                let mut number = payload::to_f64(&value).ok_or(Rejected::NotNumber)?;
                if let Some(factor) = self.factor {
                    number *= factor;
                }
                if let Some(scale) = self.scale {
                    let position = if self.invert {
                        (scale.max - number) / (scale.max - scale.min)
                    } else {
                        (number - scale.min) / (scale.max - scale.min)
                    };
                    number = min as f64 + position * (max - min) as f64;
                }
                Ok(ty.integer(number))
            }
        }
    }

    /// Turns an attribute value into the wire value of a `set` message (before the object form
    /// is applied); `None` when the value has no representation under this mapping.
    #[must_use]
    pub fn outbound(&self, ty: ValueType, value: &Value) -> Option<Json> {
        let wire = match ty {
            ValueType::Bool => {
                let flag = bool::try_from(value.clone()).ok()? ^ self.invert;
                self.map_key(ty, &Value::Bool(flag))
                    .unwrap_or(Json::Bool(flag))
            }
            // With a `map` the source has its own words, and only those: a value the map
            // does not name has no representation.
            ValueType::Choice(_) if !self.map.is_empty() => self.map_key(ty, value)?,
            ValueType::Choice(_) => Json::String(String::from(ty.word_of(value)?)),
            ValueType::Integer { min, max, .. } => {
                if let Some(key) = self.map_key(ty, value) {
                    key
                } else {
                    let mut number = ty.number_of(value)?;
                    if let Some(factor) = self.factor {
                        number /= factor;
                    }
                    if let Some(scale) = self.scale {
                        let position = (number - min as f64) / (max - min) as f64;
                        number = if self.invert {
                            scale.max - position * (scale.max - scale.min)
                        } else {
                            scale.min + position * (scale.max - scale.min)
                        };
                        if scale.min.fract() == 0.0 && scale.max.fract() == 0.0 {
                            number = number.round();
                        }
                    }
                    payload::number(number)
                }
            }
        };
        Some(match &self.path {
            Some(pointer) => payload::nest(pointer, wire),
            None => wire,
        })
    }

    /// The first `map` key whose value is `value` (read as the attribute's type, like
    /// [`validate`](Self::validate) reads it), as the wire value.
    fn map_key(&self, ty: ValueType, value: &Value) -> Option<Json> {
        self.map
            .iter()
            .find(|(_, mapped)| ty.constant(mapped).ok().as_ref() == Some(value))
            .map(|(key, _)| Json::String(key.clone()))
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::Value;
    use proptest::prelude::*;
    use serde_json::json;

    use super::{Choice, IntKind, Rejected, Scale, Transform, ValueType};

    const LEVEL: ValueType = ValueType::Integer {
        kind: IntKind::U8,
        min: 1,
        max: 254,
        nullable: true,
    };
    const TEMPERATURE: ValueType = ValueType::Integer {
        kind: IntKind::I16,
        min: -27315,
        max: 32767,
        nullable: true,
    };
    const OCCUPANCY: ValueType = ValueType::Integer {
        kind: IntKind::U8,
        min: 0,
        max: 1,
        nullable: false,
    };
    /// A position of a window covering: hundredths of a percent, 0 is open.
    const POSITION: ValueType = ValueType::Integer {
        kind: IntKind::U16,
        min: 0,
        max: 10000,
        nullable: true,
    };
    const COMMAND: ValueType = ValueType::Choice(&[
        Choice {
            name: "open",
            value: 0,
        },
        Choice {
            name: "close",
            value: 1,
        },
        Choice {
            name: "stop",
            value: 2,
        },
    ]);

    fn scale(min: f64, max: f64) -> Transform {
        Transform {
            scale: Some(Scale { min, max }),
            ..Transform::default()
        }
    }

    #[test]
    fn identity_rounds_and_clamps() {
        let identity = Transform::default();
        assert_eq!(
            identity.inbound(LEVEL, Some(json!(128))),
            Ok(Value::U8(128))
        );
        assert_eq!(
            identity.inbound(LEVEL, Some(json!("77"))),
            Ok(Value::U8(77))
        );
        assert_eq!(identity.inbound(LEVEL, Some(json!(0))), Ok(Value::U8(1)));
        assert_eq!(
            identity.inbound(LEVEL, Some(json!(999))),
            Ok(Value::U8(254))
        );
        assert_eq!(identity.inbound(LEVEL, Some(json!(2.5))), Ok(Value::U8(3)));
        assert_eq!(identity.inbound(LEVEL, None), Ok(Value::Null));
        assert_eq!(identity.inbound(LEVEL, Some(json!(null))), Ok(Value::Null));
        assert_eq!(identity.inbound(OCCUPANCY, None), Err(Rejected::Empty));
        assert_eq!(
            identity.inbound(OCCUPANCY, Some(json!(null))),
            Err(Rejected::Null)
        );
        assert_eq!(
            identity.inbound(OCCUPANCY, Some(json!(true))),
            Ok(Value::U8(1))
        );
        assert_eq!(
            identity.inbound(LEVEL, Some(json!("x"))),
            Err(Rejected::NotNumber)
        );
        assert_eq!(
            identity.inbound(ValueType::Bool, Some(json!("ON"))),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            identity.inbound(
                ValueType::Bool,
                Some(json!({"val": "off", "ts": 1, "lc": 1}))
            ),
            Ok(Value::Bool(false))
        );
        assert_eq!(
            identity.inbound(ValueType::Bool, Some(json!(3))),
            Err(Rejected::NotBoolean)
        );
        assert_eq!(
            identity.outbound(ValueType::Bool, &Value::Bool(true)),
            Some(json!(true))
        );
        assert_eq!(identity.outbound(LEVEL, &Value::U8(5)), Some(json!(5)));
        assert_eq!(identity.outbound(LEVEL, &Value::Null), None);
    }

    #[test]
    fn path_replaces_the_val_unwrapping() {
        let transform = Transform {
            path: Some(String::from("/state/on")),
            ..Transform::default()
        };
        let payload = json!({"state": {"on": true}, "val": false});
        assert_eq!(
            transform.inbound(ValueType::Bool, Some(payload)),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            transform.inbound(ValueType::Bool, Some(json!({"val": true}))),
            Err(Rejected::MissingPath)
        );
        assert_eq!(
            transform.outbound(ValueType::Bool, &Value::Bool(false)),
            Some(json!({"state": {"on": false}}))
        );
    }

    #[test]
    fn map_matches_case_insensitively_and_inverts_to_the_key() {
        let transform = Transform {
            map: vec![
                (String::from("ON"), json!(true)),
                (String::from("OFF"), json!(false)),
            ],
            ..Transform::default()
        };
        assert!(transform.validate(ValueType::Bool).is_ok());
        assert_eq!(
            transform.inbound(ValueType::Bool, Some(json!("on"))),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            transform.inbound(ValueType::Bool, Some(json!("dim"))),
            Err(Rejected::Unmapped)
        );
        assert_eq!(
            transform.outbound(ValueType::Bool, &Value::Bool(false)),
            Some(json!("OFF"))
        );
        let numeric = Transform {
            map: vec![
                (String::from("low"), json!(1)),
                (String::from("high"), json!(254)),
            ],
            ..Transform::default()
        };
        assert_eq!(
            numeric.inbound(LEVEL, Some(json!("HIGH"))),
            Ok(Value::U8(254))
        );
        assert_eq!(numeric.outbound(LEVEL, &Value::U8(1)), Some(json!("low")));
        assert_eq!(numeric.outbound(LEVEL, &Value::U8(7)), Some(json!(7)));
    }

    #[test]
    fn factor_and_scale_convert_both_ways() {
        let factor = Transform {
            factor: Some(100.0),
            ..Transform::default()
        };
        assert_eq!(
            factor.inbound(TEMPERATURE, Some(json!(21.5))),
            Ok(Value::I16(2150))
        );
        assert_eq!(
            factor.inbound(TEMPERATURE, Some(json!({"val": 22.25}))),
            Ok(Value::I16(2225))
        );
        assert_eq!(
            factor.outbound(TEMPERATURE, &Value::I16(2150)),
            Some(json!(21.5))
        );

        let percent = scale(0.0, 100.0);
        assert_eq!(percent.inbound(LEVEL, Some(json!(0))), Ok(Value::U8(1)));
        assert_eq!(percent.inbound(LEVEL, Some(json!(100))), Ok(Value::U8(254)));
        assert_eq!(percent.inbound(LEVEL, Some(json!(50))), Ok(Value::U8(128)));
        assert_eq!(percent.inbound(LEVEL, Some(json!(150))), Ok(Value::U8(254)));
        assert_eq!(percent.outbound(LEVEL, &Value::U8(254)), Some(json!(100)));
        assert_eq!(percent.outbound(LEVEL, &Value::U8(1)), Some(json!(0)));

        let inverted = Transform {
            invert: true,
            ..scale(0.0, 100.0)
        };
        assert_eq!(inverted.inbound(LEVEL, Some(json!(0))), Ok(Value::U8(254)));
        assert_eq!(inverted.outbound(LEVEL, &Value::U8(254)), Some(json!(0)));

        let fraction = scale(0.0, 1.0);
        assert_eq!(
            fraction.inbound(LEVEL, Some(json!(0.5))),
            Ok(Value::U8(128))
        );
        let out = fraction.outbound(LEVEL, &Value::U8(254)).unwrap();
        assert_eq!(out, json!(1));
    }

    #[test]
    fn percent_converts_to_a_covering_position_both_ways() {
        // A source that counts like Matter: 0 % is open, 100 % closed.
        let percent = scale(0.0, 100.0);
        assert!(percent.validate(POSITION).is_ok());
        for (wire, position) in [(0, 0), (50, 5000), (100, 10000), (1, 100), (99, 9900)] {
            assert_eq!(
                percent.inbound(POSITION, Some(json!(wire))),
                Ok(Value::U16(position))
            );
            assert_eq!(
                percent.outbound(POSITION, &Value::U16(position)),
                Some(json!(wire))
            );
        }
        // Fractions of a percent are kept inbound and rounded to whole percent outbound.
        assert_eq!(
            percent.inbound(POSITION, Some(json!(33.333))),
            Ok(Value::U16(3333))
        );
        assert_eq!(
            percent.inbound(POSITION, Some(json!(0.004))),
            Ok(Value::U16(0))
        );
        assert_eq!(
            percent.inbound(POSITION, Some(json!(0.005))),
            Ok(Value::U16(1))
        );
        for (position, wire) in [
            (3333, 33),
            (3349, 33),
            (3350, 34),
            (49, 0),
            (50, 1),
            (9950, 100),
        ] {
            assert_eq!(
                percent.outbound(POSITION, &Value::U16(position)),
                Some(json!(wire)),
                "{position}"
            );
        }
        // Out of range is clamped, never wrapped; nothing is no position.
        assert_eq!(
            percent.inbound(POSITION, Some(json!(250))),
            Ok(Value::U16(10000))
        );
        assert_eq!(
            percent.inbound(POSITION, Some(json!(-3))),
            Ok(Value::U16(0))
        );
        assert_eq!(percent.inbound(POSITION, None), Ok(Value::Null));
        assert_eq!(
            percent.inbound(POSITION, Some(json!(null))),
            Ok(Value::Null)
        );
        assert_eq!(percent.outbound(POSITION, &Value::Null), None);

        // A source where 100 % is open: `invert` reverses the direction.
        let inverted = Transform {
            invert: true,
            ..scale(0.0, 100.0)
        };
        assert!(inverted.validate(POSITION).is_ok());
        for (wire, position) in [(100, 0), (50, 5000), (0, 10000), (75, 2500), (1, 9900)] {
            assert_eq!(
                inverted.inbound(POSITION, Some(json!(wire))),
                Ok(Value::U16(position))
            );
            assert_eq!(
                inverted.outbound(POSITION, &Value::U16(position)),
                Some(json!(wire))
            );
        }
        assert_eq!(
            inverted.outbound(POSITION, &Value::U16(3333)),
            Some(json!(67))
        );
        assert_eq!(
            inverted.inbound(POSITION, Some(json!({"val": 100, "ts": 1}))),
            Ok(Value::U16(0))
        );
        // Without a scale the payload is the position itself.
        let identity = Transform::default();
        assert_eq!(
            identity.inbound(POSITION, Some(json!(2500))),
            Ok(Value::U16(2500))
        );
        assert_eq!(
            identity.outbound(POSITION, &Value::U16(2500)),
            Some(json!(2500))
        );
    }

    #[test]
    fn a_choice_is_read_and_published_as_its_words() {
        let identity = Transform::default();
        assert!(identity.validate(COMMAND).is_ok());
        assert_eq!(
            identity.outbound(COMMAND, &Value::U8(0)),
            Some(json!("open"))
        );
        assert_eq!(
            identity.outbound(COMMAND, &Value::U8(2)),
            Some(json!("stop"))
        );
        assert_eq!(identity.outbound(COMMAND, &Value::U8(3)), None);
        assert_eq!(identity.outbound(COMMAND, &Value::Null), None);
        assert_eq!(
            identity.inbound(COMMAND, Some(json!("Close"))),
            Ok(Value::U8(1))
        );
        assert_eq!(
            identity.inbound(COMMAND, Some(json!({"val": "stop"}))),
            Ok(Value::U8(2))
        );
        assert_eq!(
            identity.inbound(COMMAND, Some(json!("ajar"))),
            Err(Rejected::NotAWord)
        );
        assert_eq!(
            identity.inbound(COMMAND, Some(json!(1))),
            Err(Rejected::NotAWord)
        );
        assert_eq!(identity.inbound(COMMAND, None), Err(Rejected::Empty));
        assert_eq!(
            identity.inbound(COMMAND, Some(json!(null))),
            Err(Rejected::Null)
        );

        // The source's own words, inside its JSON object.
        let z2m = Transform {
            path: Some(String::from("/state")),
            map: vec![
                (String::from("OPEN"), json!("open")),
                (String::from("CLOSE"), json!("close")),
            ],
            ..Transform::default()
        };
        assert!(z2m.validate(COMMAND).is_ok());
        assert_eq!(
            z2m.outbound(COMMAND, &Value::U8(0)),
            Some(json!({"state": "OPEN"}))
        );
        assert_eq!(
            z2m.outbound(COMMAND, &Value::U8(1)),
            Some(json!({"state": "CLOSE"}))
        );
        // A word the source does not have is not sent in ours.
        assert_eq!(z2m.outbound(COMMAND, &Value::U8(2)), None);
        assert_eq!(
            z2m.inbound(COMMAND, Some(json!({"state": "close"}))),
            Ok(Value::U8(1))
        );
        assert_eq!(
            z2m.inbound(COMMAND, Some(json!({"state": "stop"}))),
            Err(Rejected::Unmapped)
        );

        assert_eq!(COMMAND.to_string(), "one of `open`, `close` or `stop`");
        assert_eq!(COMMAND.constant(&json!("STOP")), Ok(Value::U8(2)));
        assert_eq!(
            COMMAND.constant(&json!("up")),
            Err(String::from("must be `open`, `close` or `stop`"))
        );
        assert!(COMMAND.constant(&json!(0)).is_err());
        assert_eq!(COMMAND.range(), None);
        assert!(!COMMAND.is_nullable());
        assert_eq!(COMMAND.word_of(&Value::U8(1)), Some("close"));
        assert_eq!(POSITION.word_of(&Value::U8(1)), None);
    }

    #[test]
    fn a_choice_takes_no_arithmetic() {
        let bad_word = Transform {
            map: vec![(String::from("UP"), json!("up"))],
            ..Transform::default()
        };
        let message = bad_word.validate(COMMAND).unwrap_err();
        assert!(message.contains("`UP`"), "{message}");
        assert!(message.contains("`open`, `close` or `stop`"), "{message}");
        assert!(
            scale(0.0, 1.0)
                .validate(COMMAND)
                .unwrap_err()
                .contains("scale")
        );
        let factor = Transform {
            factor: Some(2.0),
            ..Transform::default()
        };
        assert!(factor.validate(COMMAND).unwrap_err().contains("factor"));
        let invert = Transform {
            invert: true,
            ..Transform::default()
        };
        assert!(invert.validate(COMMAND).unwrap_err().contains("invert"));
    }

    #[test]
    fn invert_negates_booleans() {
        let transform = Transform {
            invert: true,
            ..Transform::default()
        };
        assert_eq!(
            transform.inbound(ValueType::Bool, Some(json!(true))),
            Ok(Value::Bool(false))
        );
        assert_eq!(
            transform.outbound(ValueType::Bool, &Value::Bool(false)),
            Some(json!(true))
        );
    }

    #[test]
    fn validation_rejects_transforms_that_do_not_fit() {
        let scale_on_bool = scale(0.0, 1.0);
        assert!(
            scale_on_bool
                .validate(ValueType::Bool)
                .unwrap_err()
                .contains("scale")
        );
        let factor_on_bool = Transform {
            factor: Some(2.0),
            ..Transform::default()
        };
        assert!(
            factor_on_bool
                .validate(ValueType::Bool)
                .unwrap_err()
                .contains("factor")
        );
        let invert_number = Transform {
            invert: true,
            ..Transform::default()
        };
        assert!(
            invert_number
                .validate(LEVEL)
                .unwrap_err()
                .contains("invert")
        );
        let both = Transform {
            factor: Some(2.0),
            ..scale(0.0, 1.0)
        };
        assert!(both.validate(LEVEL).unwrap_err().contains("exclude"));
        let map_and_factor = Transform {
            map: vec![(String::from("a"), json!(1))],
            factor: Some(2.0),
            ..Transform::default()
        };
        assert!(map_and_factor.validate(LEVEL).unwrap_err().contains("map"));
        let bad_map = Transform {
            map: vec![(String::from("a"), json!("x"))],
            ..Transform::default()
        };
        assert!(bad_map.validate(LEVEL).unwrap_err().contains("`a`"));
        let bad_path = Transform {
            path: Some(String::from("state.on")),
            ..Transform::default()
        };
        assert!(bad_path.validate(LEVEL).unwrap_err().contains("path"));
        assert!(scale(1.0, 1.0).validate(LEVEL).is_err());
        let zero = Transform {
            factor: Some(0.0),
            ..Transform::default()
        };
        assert!(zero.validate(LEVEL).is_err());
        assert!(scale(0.0, 100.0).validate(LEVEL).is_ok());
    }

    #[test]
    fn constants_are_type_checked() {
        assert_eq!(
            ValueType::Bool.constant(&json!("on")),
            Ok(Value::Bool(true))
        );
        assert_eq!(LEVEL.constant(&json!(10)), Ok(Value::U8(10)));
        assert_eq!(LEVEL.constant(&json!(null)), Ok(Value::Null));
        assert!(LEVEL.constant(&json!(300)).is_err());
        assert!(LEVEL.constant(&json!(1.5)).is_err());
        assert!(OCCUPANCY.constant(&json!(null)).is_err());
        assert!(ValueType::Bool.constant(&json!(7)).is_err());
        assert_eq!(LEVEL.to_string(), "an integer from 1 to 254 or null");
    }

    #[test]
    fn damaged_payloads_never_panic() {
        let transforms = [
            Transform::default(),
            scale(0.0, 100.0),
            Transform {
                factor: Some(1e300),
                ..Transform::default()
            },
            Transform {
                path: Some(String::from("/a/b")),
                ..Transform::default()
            },
            Transform {
                map: vec![(String::from("x"), json!(1))],
                ..Transform::default()
            },
        ];
        let payloads = [
            json!(1e308),
            json!(-1e308),
            json!("1e999"),
            json!("NaN"),
            json!([[[]]]),
            json!({"val": {"val": null}}),
            json!({"a": [1, 2]}),
            json!(""),
            json!(f64::MAX),
        ];
        for transform in &transforms {
            for ty in [
                ValueType::Bool,
                LEVEL,
                TEMPERATURE,
                OCCUPANCY,
                POSITION,
                COMMAND,
            ] {
                for payload in &payloads {
                    let _ = transform.inbound(ty, Some(payload.clone()));
                }
                let _ = transform.outbound(ty, &Value::U8(200));
                let _ = transform.outbound(ty, &Value::I16(-30000));
                let _ = transform.outbound(ty, &Value::Utf8(String::from("x")));
            }
        }
    }

    fn integer_types() -> impl Strategy<Value = ValueType> {
        prop_oneof![Just(LEVEL), Just(TEMPERATURE), Just(OCCUPANCY)]
    }

    proptest! {
        /// Every invertible transform gives the attribute value back after a round trip through
        /// the wire value: factors, scales at least as fine as the attribute's range, booleans
        /// with `invert`, and maps.
        #[test]
        fn transforms_round_trip(
            ty in integer_types(),
            seed in 0_i64..=70_000,
            factor in prop_oneof![Just(1.0), Just(10.0), Just(100.0), Just(1000.0)],
            width_extra in 0_i64..=100_000,
            invert in any::<bool>(),
            flag in any::<bool>(),
        ) {
            let (min, max) = ty.range().unwrap();
            let value = ty.integer((min + seed.rem_euclid(max - min + 1)) as f64);

            let by_factor = Transform { factor: Some(factor), ..Transform::default() };
            let wire = by_factor.outbound(ty, &value).unwrap();
            prop_assert_eq!(by_factor.inbound(ty, Some(wire)), Ok(value.clone()));

            let width = (max - min) + width_extra;
            let by_scale = Transform {
                scale: Some(Scale { min: 0.0, max: width as f64 }),
                invert,
                ..Transform::default()
            };
            let wire = by_scale.outbound(ty, &value).unwrap();
            prop_assert_eq!(by_scale.inbound(ty, Some(wire)), Ok(value.clone()));

            let by_map = Transform {
                map: vec![
                    (String::from("lo"), json!(min)),
                    (String::from("hi"), json!(max)),
                ],
                ..Transform::default()
            };
            for edge in [ty.integer(min as f64), ty.integer(max as f64)] {
                let wire = by_map.outbound(ty, &edge).unwrap();
                prop_assert!(wire.is_string());
                prop_assert_eq!(by_map.inbound(ty, Some(wire)), Ok(edge));
            }

            let boolean = Transform { invert, ..Transform::default() };
            let wire = boolean.outbound(ValueType::Bool, &Value::Bool(flag)).unwrap();
            prop_assert_eq!(boolean.inbound(ValueType::Bool, Some(wire)), Ok(Value::Bool(flag)));
        }

        /// A coarser integer payload range survives the round trip payload → attribute → payload.
        #[test]
        fn coarse_scales_round_trip_from_the_wire(percent in 0_i64..=100, invert in any::<bool>()) {
            let transform = Transform {
                scale: Some(Scale { min: 0.0, max: 100.0 }),
                invert,
                ..Transform::default()
            };
            let attribute = transform.inbound(LEVEL, Some(json!(percent))).unwrap();
            prop_assert_eq!(transform.outbound(LEVEL, &attribute), Some(json!(percent)));
        }
    }
}
