//! Loading a variable block from a config: a flat map, or `scope` and `vars` with an optional
//! `separator`.
//!
//! `vars` holding a map tells the two apart. Read before it, any other key could still be a
//! variable of a flat block, so only a key that follows `vars` reaches the deserializer as
//! ignored.

use std::fmt;

use indexmap::IndexMap;
use serde::de::value::MapAccessDeserializer;
use serde::de::{
    self, Deserialize, Deserializer, IgnoredAny, IntoDeserializer, MapAccess, Visitor,
};

use super::{Variables, VariablesType};
use crate::commands::config_text::Scalar;

const SCOPE: &str = "scope";
const VARS: &str = "vars";
const SEPARATOR: &str = "separator";

/// The value of `scope`: a scope of a block, or the text of a variable of that name.
enum ScopeValue {
    Text(String),
    Scope(VariablesType),
}

impl<'de> Deserialize<'de> for ScopeValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ScopeVisitor;

        impl<'de> Visitor<'de> for ScopeVisitor {
            type Value = ScopeValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a scope")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<ScopeValue, E> {
                Ok(ScopeValue::Text(text.to_owned()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<ScopeValue, A::Error> {
                VariablesType::deserialize(MapAccessDeserializer::new(map)).map(ScopeValue::Scope)
            }
        }

        deserializer.deserialize_any(ScopeVisitor)
    }
}

/// The value of `vars`: a block's variables, or the text of a variable of that name.
enum VarsValue {
    Text(String),
    Vars(IndexMap<String, String>),
}

impl<'de> Deserialize<'de> for VarsValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct VarsVisitor;

        impl<'de> Visitor<'de> for VarsVisitor {
            type Value = VarsValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of variables")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<VarsValue, E> {
                Ok(VarsValue::Text(text.to_owned()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<VarsValue, A::Error> {
                let mut vars = Flat::default();
                while let Some((name, value)) = map.next_entry()? {
                    vars.insert(name, value);
                }
                vars.read()
                    .map(VarsValue::Vars)
            }
        }

        deserializer.deserialize_any(VarsVisitor)
    }
}

/// Entries read as variables, and the first that cannot be one.
#[derive(Default)]
struct Flat {
    vars: IndexMap<String, String>,
    refused: Option<String>,
}

impl Flat {
    fn insert(&mut self, name: Scalar, value: Scalar) {
        match (name, value) {
            (Scalar::Text(name), Scalar::Text(value)) => {
                self.vars
                    .insert(name, value);
            }
            (Scalar::Text(name), _) => self.refuse(format!("variable {name}: not a string value")),
            (_, _) => self.refuse("a variable name is not a string".to_owned()),
        }
    }

    fn refuse(&mut self, why: String) {
        self.refused
            .get_or_insert(why);
    }

    fn read<E: de::Error>(self) -> Result<IndexMap<String, String>, E> {
        match self.refused {
            Some(why) => Err(E::custom(why)),
            None => Ok(self.vars),
        }
    }
}

/// A block as written, before the checks [`Variables`] runs on it.
struct Block {
    scope: VariablesType,
    vars: IndexMap<String, String>,
    separator: Option<char>,
}

struct BlockVisitor;

impl<'de> Visitor<'de> for BlockVisitor {
    type Value = Block;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a map of variables, or one of `scope`, `vars` and `separator`")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Block, A::Error> {
        let mut flat = Flat::default();
        let (mut scope, mut vars, mut separator) = (None, None, None);
        let mut repeated = None;
        while let Some(key) = map.next_key::<Scalar>()? {
            let name = match &key {
                Scalar::Text(name) => name.as_str(),
                _ => "",
            };
            match name {
                SCOPE => {
                    let value = map.next_value::<ScopeValue>()?;
                    let as_variable = match &value {
                        ScopeValue::Text(text) => Scalar::Text(text.clone()),
                        ScopeValue::Scope(_) => Scalar::Other,
                    };
                    flat.insert(key, as_variable);
                    if scope
                        .replace(value)
                        .is_some()
                    {
                        repeated = Some(SCOPE);
                    }
                }
                VARS => {
                    let as_variable = match map.next_value()? {
                        VarsValue::Text(text) => {
                            if vars.is_some() {
                                repeated = Some(VARS);
                            }
                            Scalar::Text(text)
                        }
                        VarsValue::Vars(read) => {
                            if flat
                                .vars
                                .contains_key(VARS)
                                || vars
                                    .replace(read)
                                    .is_some()
                            {
                                repeated = Some(VARS);
                            }
                            Scalar::Other
                        }
                    };
                    flat.insert(key, as_variable);
                }
                SEPARATOR => {
                    let value = map.next_value::<Scalar>()?;
                    flat.insert(key, value.clone());
                    if separator
                        .replace(value)
                        .is_some()
                    {
                        repeated = Some(SEPARATOR);
                    }
                }
                _ if vars.is_some() => {
                    map.next_value::<IgnoredAny>()?;
                }
                _ => flat.insert(key, map.next_value()?),
            }
        }
        let Some(vars) = vars else {
            return Ok(Block {
                scope: VariablesType::Default,
                vars: flat.read()?,
                separator: None,
            });
        };
        if let Some(field) = repeated {
            return Err(de::Error::duplicate_field(field));
        }
        let scope = match scope.ok_or_else(|| de::Error::missing_field(SCOPE))? {
            ScopeValue::Scope(scope) => scope,
            ScopeValue::Text(name) => VariablesType::deserialize(name.into_deserializer())?,
        };
        let separator = match separator {
            None | Some(Scalar::Null) => None,
            Some(Scalar::Text(text)) => Some(char::deserialize(text.into_deserializer())?),
            Some(Scalar::Other) => {
                return Err(de::Error::custom("the separator is not a character"))
            }
        };
        Ok(Block {
            scope,
            vars,
            separator,
        })
    }
}

impl<'de> Deserialize<'de> for Variables {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let block = deserializer.deserialize_any(BlockVisitor)?;
        // A config naming a value the wire cannot carry fails at load rather
        // than on the call it was loaded for.
        let vars = Self::from_pairs(block.scope, block.vars).map_err(de::Error::custom)?;
        match block.separator {
            Some(sep) => vars
                .with_separator(sep)
                .map_err(de::Error::custom),
            None => Ok(vars),
        }
    }
}
