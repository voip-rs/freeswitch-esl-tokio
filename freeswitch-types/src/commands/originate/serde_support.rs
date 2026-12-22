//! Serializing an [`Originate`], and loading one from a config, where its target is one of three
//! keys beside its endpoint. The first of them names the target; another is unread, as any key no
//! field takes, and reaches the deserializer as ignored.

use serde::de::{Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use super::*;
use crate::commands::config_text::{Scalar, Text};

/// An [`Originate`] as a config holds it.
#[derive(serde::Serialize)]
struct OriginateRaw {
    endpoint: Endpoint,
    #[serde(flatten)]
    target: OriginateTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    dialplan: Option<DialplanType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cid_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cid_num: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    argv_separator: Option<char>,
}

impl TryFrom<OriginateRaw> for Originate {
    type Error = OriginateError;

    fn try_from(raw: OriginateRaw) -> Result<Self, Self::Error> {
        let originate = Self {
            endpoint: raw.endpoint,
            target: raw.target,
            dialplan: raw.dialplan,
            context: raw.context,
            cid_name: raw.cid_name,
            cid_num: raw.cid_num,
            timeout: raw
                .timeout_secs
                .map(Duration::from_secs),
            // A config file names applications, not a wire separator.
            inline_delimiter: None,
            argv_separator: None,
        }
        .checked()?;
        match raw.argv_separator {
            Some(sep) => originate.with_argv_separator(sep),
            None => Ok(originate),
        }
    }
}

impl From<Originate> for OriginateRaw {
    fn from(o: Originate) -> Self {
        Self {
            endpoint: o.endpoint,
            target: o.target,
            dialplan: o.dialplan,
            context: o.context,
            cid_name: o.cid_name,
            cid_num: o.cid_num,
            timeout_secs: o
                .timeout
                .map(wire_seconds),
            argv_separator: o.argv_separator,
        }
    }
}

impl serde::Serialize for Originate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        OriginateRaw::from(self.clone()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Originate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = deserializer.deserialize_map(OriginateVisitor)?;
        Originate::try_from(raw).map_err(D::Error::custom)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    Endpoint,
    Extension,
    Application,
    InlineApplications,
    Dialplan,
    Context,
    CidName,
    CidNum,
    TimeoutSecs,
    ArgvSeparator,
    #[serde(other)]
    Unread,
}

/// The next value of `map` into the empty `slot` of the field `name`.
fn read<'de, A: MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut A,
    slot: &mut Option<T>,
    name: &'static str,
) -> Result<(), A::Error> {
    if slot.is_some() {
        return Err(A::Error::duplicate_field(name));
    }
    *slot = Some(map.next_value()?);
    Ok(())
}

struct OriginateVisitor;

impl<'de> Visitor<'de> for OriginateVisitor {
    type Value = OriginateRaw;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an originate command")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OriginateRaw, A::Error> {
        let (mut endpoint, mut target, mut dialplan, mut context) = (None, None, None, None);
        let (mut cid_name, mut cid_num, mut timeout_secs) = (None, None, None);
        let mut argv_separator = None;
        while let Some(field) = map.next_key()? {
            match field {
                Field::Endpoint => read(&mut map, &mut endpoint, "endpoint")?,
                Field::Extension if target.is_none() => {
                    let Text(extension) = map.next_value()?;
                    target = Some(OriginateTarget::Extension(extension));
                }
                Field::Application if target.is_none() => {
                    let TargetApplication(app) = map.next_value()?;
                    target = Some(OriginateTarget::Application(app));
                }
                Field::InlineApplications if target.is_none() => {
                    let apps: Vec<TargetApplication> = map.next_value()?;
                    let apps = apps
                        .into_iter()
                        .map(|TargetApplication(app)| app)
                        .collect();
                    target = Some(OriginateTarget::InlineApplications(apps));
                }
                Field::Dialplan => read(&mut map, &mut dialplan, "dialplan")?,
                Field::Context => read(&mut map, &mut context, "context")?,
                Field::CidName => read(&mut map, &mut cid_name, "cid_name")?,
                Field::CidNum => read(&mut map, &mut cid_num, "cid_num")?,
                Field::TimeoutSecs => read(&mut map, &mut timeout_secs, "timeout_secs")?,
                Field::ArgvSeparator => read(&mut map, &mut argv_separator, "argv_separator")?,
                Field::Extension
                | Field::Application
                | Field::InlineApplications
                | Field::Unread => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(OriginateRaw {
            endpoint: endpoint.ok_or_else(|| A::Error::missing_field("endpoint"))?,
            target: target.ok_or_else(|| {
                A::Error::custom("missing `extension`, `application` or `inline_applications`")
            })?,
            dialplan: dialplan.flatten(),
            context: context.flatten(),
            cid_name: cid_name.flatten(),
            cid_num: cid_num.flatten(),
            timeout_secs: timeout_secs.flatten(),
            argv_separator: argv_separator.flatten(),
        })
    }
}

/// An application of an originate's target, as a map or as its name and arguments in a list.
struct TargetApplication(Application);

impl TargetApplication {
    fn new(Text(name): Text, args: Option<Text>) -> Self {
        Self(Application::new(name, args.map(|Text(args)| args)))
    }
}

impl<'de> Deserialize<'de> for TargetApplication {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ApplicationVisitor;

        impl<'de> Visitor<'de> for ApplicationVisitor {
            type Value = TargetApplication;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an application")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut name, mut args) = (None, None);
                while let Some(key) = map.next_key()? {
                    match key {
                        Scalar::Text(key) if key == "name" => read(&mut map, &mut name, "name")?,
                        Scalar::Text(key) if key == "args" => read(&mut map, &mut args, "args")?,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let name = name.ok_or_else(|| A::Error::missing_field("name"))?;
                Ok(TargetApplication::new(name, args.flatten()))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let name = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::missing_field("name"))?;
                let args = seq.next_element::<Option<Text>>()?;
                Ok(TargetApplication::new(name, args.flatten()))
            }
        }

        deserializer.deserialize_any(ApplicationVisitor)
    }
}
