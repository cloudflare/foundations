//! Deserialization of settings from environment variables.

use super::Settings;
use crate::BootstrapResult;
use anyhow::{anyhow, bail};
use serde::de::value::{MapDeserializer, StrDeserializer};
use serde::de::{self, Deserializer, Error as _, IntoDeserializer, Visitor};
use serde_yaml::{Error, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;

/// Parse settings from environment variables that start with `prefix` and an underscore.
///
/// The rest of a variable's name is the path of the setting in upper case, joined with
/// underscores. Characters other than ASCII letters and digits are replaced with underscores.
/// Variables that are not set leave the setting at its default value, as in a YAML file.
///
/// - Strings are used as they are. Other values are parsed as YAML.
/// - The path of an enum variant with a value includes the name of the variant.
/// - Lists are set with a single variable, e.g. `[1, 2]`. This also works for maps, structs and
///   enum variants.
/// - A variable per key can be used for maps with lowercase keys and plain values.
/// - `null` unsets an optional setting.
///
/// A struct with a `#[serde(flatten)]` field does not expose the names of its fields, so structs
/// and enum variants nested in it have to be set with a single variable.
///
/// If a variable matches several fields, the field with the longest name is used.
///
/// Returns an error if there are no variables with the given prefix. Variables that don't match
/// any field are errors for structs with `#[serde(deny_unknown_fields)]`, so the prefix should not
/// be shared with other software. For example, Kubernetes adds variables such as `FOO_PORT` for a
/// service named `foo`.
///
/// # Examples
/// ```
/// use foundations::settings::{from_env, settings};
/// use std::path::PathBuf;
///
/// #[settings]
/// struct Server {
///     max_connections: u32,
///     hosts: Vec<String>,
///     log: Log,
/// }
///
/// #[settings]
/// enum Log {
///     #[default]
///     Terminal,
///     File(PathBuf),
/// }
///
/// #[settings]
/// struct ServiceSettings {
///     server: Server,
/// }
///
/// # // SAFETY: no other threads are running.
/// # unsafe {
/// #     std::env::set_var("MY_SERVICE_SERVER_MAX_CONNECTIONS", "10");
/// #     std::env::set_var("MY_SERVICE_SERVER_HOSTS", "[a.example, b.example]");
/// #     std::env::set_var("MY_SERVICE_SERVER_LOG_FILE", "/var/log/my_service.log");
/// # }
/// // MY_SERVICE_SERVER_MAX_CONNECTIONS=10
/// // MY_SERVICE_SERVER_HOSTS='[a.example, b.example]'
/// // MY_SERVICE_SERVER_LOG_FILE=/var/log/my_service.log
/// let settings: ServiceSettings = from_env("MY_SERVICE").unwrap();
///
/// assert_eq!(settings.server.max_connections, 10);
/// assert_eq!(settings.server.hosts, ["a.example", "b.example"]);
/// assert!(matches!(settings.server.log, Log::File(path) if path.ends_with("my_service.log")));
/// ```
pub fn from_env<T: Settings>(prefix: &str) -> BootstrapResult<T> {
    from_vars(prefix, std::env::vars_os())
}

fn from_vars<T: Settings>(
    prefix: &str,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> BootstrapResult<T> {
    let mut root = Node::new(prefix.to_owned());

    for (name, value) in vars {
        let Some(path) = name.to_str().and_then(|name| strip_path(name, prefix)) else {
            continue;
        };

        // NOTE: the value can be a secret, so don't include it in the error.
        let value = value
            .into_string()
            .map_err(|_| anyhow!("environment variable `{prefix}_{path}` is not valid unicode"))?;

        root.children.insert(path.to_owned(), value);
    }

    if root.children.is_empty() {
        bail!("there are no environment variables that start with `{prefix}_`");
    }

    Ok(serde_path_to_error::deserialize(root)?)
}

/// Returns the part of `name` after `parent` and an underscore.
fn strip_path<'n>(name: &'n str, parent: &str) -> Option<&'n str> {
    name.strip_prefix(parent)?
        .strip_prefix('_')
        .filter(|path| !path.is_empty())
}

fn to_var_name(field: &str) -> String {
    field
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() => c.to_ascii_uppercase(),
            _ => '_',
        })
        .collect()
}

/// A setting, together with the variables that set it or anything nested in it.
struct Node {
    /// Name of the variable that sets the whole node.
    var: String,
    value: Option<String>,
    /// Values of the variables for nested settings, by the rest of the variable's name.
    children: BTreeMap<String, String>,
}

impl Node {
    fn new(var: String) -> Self {
        Self {
            var,
            value: None,
            children: BTreeMap::new(),
        }
    }

    /// Returns the value of the node, or `None` if it's set by the variables for nested settings.
    fn take_value(&mut self) -> Result<Option<String>, Error> {
        match (&self.value, self.children.keys().next()) {
            (Some(_), Some(child)) => Err(Error::custom(format!(
                "`{var}` and `{var}_{child}` can't be used together",
                var = self.var
            ))),
            _ => Ok(self.value.take()),
        }
    }

    /// Returns the value of a node that can't have nested settings.
    fn into_value(mut self) -> Result<String, Error> {
        self.take_value()?.ok_or_else(|| {
            let child = self.children.keys().next().map_or("", |child| child);

            Error::custom(format!("unexpected variable `{}_{child}`", self.var))
        })
    }

    fn into_yaml(self) -> Result<Value, Error> {
        serde_yaml::from_str(&self.into_value()?)
    }

    /// Splits the node into the nodes for `names` that are set, and the variables that don't
    /// match any of the names.
    fn split(
        self,
        names: &'static [&'static str],
    ) -> (BTreeMap<&'static str, Node>, BTreeMap<String, String>) {
        let names: Vec<_> = names
            .iter()
            .map(|name| (*name, to_var_name(name)))
            .collect();
        let mut nodes = BTreeMap::new();
        let mut unknown = BTreeMap::new();

        for (path, value) in self.children {
            let longest_match = names
                .iter()
                .filter(|(_, var)| path == *var || strip_path(&path, var).is_some())
                .max_by_key(|(_, var)| var.len());

            let Some((name, var)) = longest_match else {
                unknown.insert(path, value);
                continue;
            };

            let node = nodes
                .entry(*name)
                .or_insert_with(|| Node::new(format!("{}_{var}", self.var)));

            match strip_path(&path, var) {
                Some(path) => {
                    node.children.insert(path.to_owned(), value);
                }
                None => node.value = Some(value),
            }
        }

        (nodes, unknown)
    }

    /// Returns entries with the lowercase rest of the variable's name as the key.
    fn into_entries(
        parent: String,
        vars: BTreeMap<String, String>,
    ) -> impl Iterator<Item = (String, Node)> {
        vars.into_iter().map(move |(path, value)| {
            let mut node = Node::new(format!("{parent}_{path}"));
            node.value = Some(value);

            (path.to_ascii_lowercase(), node)
        })
    }
}

impl IntoDeserializer<'_, Error> for Node {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

macro_rules! deserialize_yaml {
    ( $( $method:ident )* ) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                self.into_yaml()?.$method(visitor)
            }
        )*
    };
}

macro_rules! deserialize_string {
    ( $( $method:ident )* ) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                visitor.visit_string(self.into_value()?)
            }
        )*
    };
}

impl<'de> Deserializer<'de> for Node {
    type Error = Error;

    deserialize_yaml! {
        deserialize_bool
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_i128
        deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64 deserialize_u128
        deserialize_f32 deserialize_f64
        deserialize_unit deserialize_seq
    }

    deserialize_string! {
        deserialize_char deserialize_str deserialize_string
        deserialize_bytes deserialize_byte_buf deserialize_identifier
    }

    fn deserialize_any<V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value, Error> {
        match self.take_value()? {
            Some(value) => serde_yaml::from_str::<Value>(&value)?.deserialize_any(visitor),
            None => visitor.visit_map(MapDeserializer::new(Node::into_entries(
                self.var,
                self.children,
            ))),
        }
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_any(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.value.as_deref() {
            Some("null" | "~") if self.children.is_empty() => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        mut self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        if let Some(value) = self.take_value()? {
            return serde_yaml::from_str::<Value>(&value)?
                .deserialize_struct(name, fields, visitor);
        }

        let var = self.var.clone();
        let (nodes, unknown) = self.split(fields);
        let nodes = nodes
            .into_iter()
            .map(|(name, node)| (name.to_owned(), node));

        // NOTE: whether unknown fields are allowed is up to the struct.
        visitor.visit_map(MapDeserializer::new(
            nodes.chain(Node::into_entries(var, unknown)),
        ))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        mut self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        if let Some(value) = self.take_value()? {
            return serde_yaml::from_str::<Value>(&value)?
                .deserialize_enum(name, variants, visitor);
        }

        let (mut nodes, unknown) = self.split(variants);

        if let Some(path) = unknown.keys().next() {
            return Err(Error::unknown_variant(&path.to_ascii_lowercase(), variants));
        }

        match (nodes.pop_first(), nodes.pop_first()) {
            (Some((variant, node)), None) => visitor.visit_enum(EnumAccess { variant, node }),
            (Some((_, a)), Some((_, b))) => Err(Error::custom(format!(
                "`{}` and `{}` set different variants",
                a.var, b.var
            ))),
            (None, _) => Err(Error::custom("expected a variant")),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_seq(visitor)
    }
}

/// An enum variant with a value.
struct EnumAccess {
    variant: &'static str,
    node: Node,
}

impl<'de> de::EnumAccess<'de> for EnumAccess {
    type Error = Error;
    type Variant = Node;

    fn variant_seed<V: de::DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Node), Error> {
        let variant: StrDeserializer<'_, Error> = self.variant.into_deserializer();

        Ok((seed.deserialize(variant)?, self.node))
    }
}

impl<'de> de::VariantAccess<'de> for Node {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        de::Deserialize::deserialize(self)
    }

    fn newtype_variant_seed<T: de::DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self)
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_seq(visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_struct("", fields, visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::collections::Map;
    use crate::settings::net::SocketAddr;
    use crate::settings::secret::{RawSecret, Secret};
    use crate::settings::settings;
    use serde::{Deserialize, Serialize};
    use std::path::PathBuf;

    #[settings(crate_path = "crate", deny_unknown_fields = true)]
    #[derive(PartialEq)]
    struct Nested {
        max_conns: u32,
        ratio: f64,
        enabled: bool,
    }

    #[settings(crate_path = "crate")]
    #[derive(PartialEq)]
    enum Output {
        #[default]
        Terminal,
        File(PathBuf),
        FileRotated(Nested),
    }

    /// Enums that don't use the `settings` macro.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    enum Plain {
        Pair(u8, u8),
        Struct { max_size: u32 },
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind")]
    enum Tagged {
        Ratio { value: f64 },
    }

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    #[serde(default)]
    struct PlainEnums {
        plain: Option<Plain>,
        tagged: Option<Tagged>,
    }

    impl Settings for PlainEnums {}

    #[settings(crate_path = "crate", deny_unknown_fields = true)]
    struct TestSettings {
        name: String,
        addr: SocketAddr,
        #[serde(default = "TestSettings::default_limit")]
        limit: Option<u32>,
        #[serde(rename = "kebab-case")]
        kebab: u8,
        #[serde(alias = "old_id")]
        id: i64,
        letter: char,
        nested: Nested,
        nested_ratio: u8,
        optional: Option<Nested>,
        output: Output,
        numbers: Vec<u32>,
        list: Vec<Nested>,
        map: Map<String, u32>,
        secret: Secret,
        raw_secret: RawSecret,
    }

    impl TestSettings {
        fn default_limit() -> Option<u32> {
            Some(5)
        }
    }

    #[settings(crate_path = "crate", deny_unknown_fields = false)]
    struct Lenient {
        a: u32,
        nested: Nested,
    }

    #[settings(crate_path = "crate", deny_unknown_fields = false)]
    struct Flattened {
        a: u32,
        nested: Nested,
        #[serde(flatten)]
        rest: Nested,
    }

    fn parse<T: Settings>(vars: &[(&str, &str)]) -> BootstrapResult<T> {
        let vars = vars.iter().map(|(name, value)| (name.into(), value.into()));

        from_vars("APP", vars)
    }

    #[track_caller]
    fn ok(vars: &[(&str, &str)]) -> TestSettings {
        parse(vars).unwrap()
    }

    #[track_caller]
    fn assert_err<T: Settings>(vars: &[(&str, &str)], expected: &str) {
        let err = parse::<T>(vars).unwrap_err().to_string();

        assert!(err.contains(expected), "{err}");
    }

    #[test]
    fn plain_values() {
        let settings = ok(&[
            ("APP_NAME", "a: [b] #c"),
            ("APP_ADDR", "127.0.0.1:80"),
            ("APP_KEBAB_CASE", "3"),
            ("APP_OLD_ID", "-4"),
            ("APP_LETTER", "1"),
            ("APP_SECRET", "123"),
            ("APP_RAW_SECRET", "[1]"),
            ("APPLICATION_NAME", "other"),
            ("OTHER_APP_NAME", "other"),
            ("APP_", "other"),
        ]);

        assert_eq!(settings.name, "a: [b] #c");
        assert_eq!(settings.addr.to_string(), "127.0.0.1:80");
        assert_eq!(settings.kebab, 3);
        assert_eq!(settings.id, -4);
        assert_eq!(settings.letter, '1');
        assert_eq!(settings.secret.expose(), "123");
        assert_eq!(settings.raw_secret.expose(), b"[1]");

        assert_eq!(ok(&[("APP_NAME", "")]).name, "");
        assert_eq!(ok(&[("APP_NAME", "null")]).name, "null");
    }

    #[test]
    fn options() {
        assert_eq!(ok(&[("APP_ID", "1")]).limit, Some(5));
        assert_eq!(ok(&[("APP_LIMIT", "7")]).limit, Some(7));
        assert_eq!(ok(&[("APP_LIMIT", "null")]).limit, None);
        assert_eq!(ok(&[("APP_LIMIT", "~")]).limit, None);
        assert_eq!(ok(&[("APP_ID", "1")]).optional, None);

        let optional = ok(&[("APP_OPTIONAL_MAX_CONNS", "1")]).optional;
        assert_eq!(optional.unwrap().max_conns, 1);
    }

    #[test]
    fn nested_structs() {
        let expected = Nested {
            max_conns: 10,
            ratio: 0.5,
            enabled: true,
        };

        let settings = ok(&[
            ("APP_NESTED_MAX_CONNS", "10"),
            ("APP_NESTED_ENABLED", "true"),
            ("APP_OPTIONAL", "{max_conns: 10, ratio: 0.5, enabled: true}"),
            // Also matches `nested.ratio`, but the field with the longest name is used.
            ("APP_NESTED_RATIO", "2"),
        ]);

        assert_eq!(
            settings.nested,
            Nested {
                ratio: 0.0,
                ..expected.clone()
            }
        );
        assert_eq!(settings.nested_ratio, 2);
        assert_eq!(settings.optional, Some(expected));
    }

    #[test]
    fn enums() {
        let nested = Nested {
            max_conns: 1,
            ..Default::default()
        };

        for (vars, expected) in [
            (&[("APP_OUTPUT", "terminal")][..], Output::Terminal),
            (
                &[("APP_OUTPUT_FILE", "/a: b")],
                Output::File("/a: b".into()),
            ),
            (&[("APP_OUTPUT", "{file: /a}")], Output::File("/a".into())),
            (
                &[("APP_OUTPUT_FILE_ROTATED_MAX_CONNS", "1")],
                Output::FileRotated(nested),
            ),
        ] {
            assert_eq!(ok(vars).output, expected);
        }

        assert_err::<TestSettings>(&[("APP_OUTPUT", "typo")], "output: unknown variant `typo`");
        assert_err::<TestSettings>(&[("APP_OUTPUT_TYPO", "1")], "unknown variant `typo`");
        assert_err::<TestSettings>(&[("APP_OUTPUT_TERMINAL", "1")], "output");
        assert_err::<TestSettings>(&[("APP_OUTPUT", "file")], "output");
        assert_err::<TestSettings>(
            &[
                ("APP_OUTPUT_FILE", "/a"),
                ("APP_OUTPUT_FILE_ROTATED_RATIO", "1"),
            ],
            "`APP_OUTPUT_FILE` and `APP_OUTPUT_FILE_ROTATED` set different variants",
        );
    }

    #[test]
    fn enums_without_settings_macro() {
        let pair: PlainEnums = parse(&[("APP_PLAIN_PAIR", "[1, 2]")]).unwrap();
        assert_eq!(pair.plain, Some(Plain::Pair(1, 2)));

        let settings: PlainEnums = parse(&[
            ("APP_PLAIN_STRUCT_MAX_SIZE", "3"),
            ("APP_TAGGED_KIND", "Ratio"),
            ("APP_TAGGED_VALUE", "0.5"),
        ])
        .unwrap();
        assert_eq!(settings.plain, Some(Plain::Struct { max_size: 3 }));
        assert_eq!(settings.tagged, Some(Tagged::Ratio { value: 0.5 }));
    }

    #[test]
    fn collections() {
        let settings = ok(&[
            ("APP_NUMBERS", "[1, 2]"),
            ("APP_LIST", "[{max_conns: 1}, {ratio: 2}]"),
            ("APP_MAP_A", "1"),
            ("APP_MAP_B_C", "2"),
        ]);

        assert_eq!(settings.numbers, [1, 2]);
        assert_eq!(settings.list[0].max_conns, 1);
        assert_eq!(settings.list[1].ratio, 2.0);
        assert_eq!(settings.map.len(), 2);
        assert_eq!(settings.map["a"], 1);
        assert_eq!(settings.map["b_c"], 2);

        assert_eq!(ok(&[("APP_MAP", "{Key: 1}")]).map["Key"], 1);

        assert_err::<TestSettings>(&[("APP_NUMBERS", "1,2")], "numbers: invalid type");
        assert_err::<TestSettings>(&[("APP_LIST_0_RATIO", "1")], "`APP_LIST_0_RATIO`");
    }

    #[test]
    fn errors() {
        assert_err::<TestSettings>(&[("APP_TYPO", "1")], "unknown field `typo`");
        assert_err::<TestSettings>(
            &[("APP_NESTED_TYPO", "1")],
            "nested.typo: unknown field `typo`",
        );
        assert_err::<TestSettings>(
            &[("APP_NESTED_MAX_CONNS", "a")],
            "nested.max_conns: invalid type",
        );
        assert_err::<TestSettings>(
            &[("APP_NAME_TYPO", "1")],
            "name: unexpected variable `APP_NAME_TYPO`",
        );
        assert_err::<TestSettings>(
            &[("APP_NESTED", "{}"), ("APP_NESTED_ENABLED", "true")],
            "`APP_NESTED` and `APP_NESTED_ENABLED` can't be used together",
        );
        assert_err::<TestSettings>(&[("APP_ID", "1"), ("APP_OLD_ID", "1")], "duplicate field");
        assert_err::<TestSettings>(&[("OTHER", "1")], "start with `APP_`");
    }

    #[test]
    fn unknown_fields_allowed() {
        let settings: Lenient = parse(&[("APP_A", "1"), ("APP_TYPO", "1")]).unwrap();

        assert_eq!(settings.a, 1);
        assert_err::<Lenient>(&[("APP_NESTED_TYPO", "1")], "unknown field `typo`");
    }

    #[test]
    fn flattened_struct() {
        let settings: Flattened = parse(&[
            ("APP_A", "1"),
            ("APP_MAX_CONNS", "2"),
            ("APP_NESTED", "{max_conns: 3}"),
        ])
        .unwrap();

        assert_eq!(settings.a, 1);
        assert_eq!(settings.rest.max_conns, 2);
        assert_eq!(settings.nested.max_conns, 3);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_unicode() {
        use std::os::unix::ffi::OsStringExt;

        let invalid = || OsString::from_vec(vec![0xff]);

        let err = from_vars::<TestSettings>("APP", [("APP_NAME".into(), invalid())]).unwrap_err();
        assert!(err.to_string().contains("`APP_NAME` is not valid unicode"));

        let vars = [("OTHER".into(), invalid()), (invalid(), invalid())];
        let vars = vars.into_iter().chain([("APP_ID".into(), "1".into())]);
        assert_eq!(from_vars::<TestSettings>("APP", vars).unwrap().id, 1);
    }

    #[cfg(all(feature = "logging", feature = "tracing"))]
    #[test]
    fn telemetry_settings() {
        use crate::telemetry::settings::{
            LogOutput, LogVerbosity, SamplingStrategy, TelemetrySettings, TracesOutput,
        };

        let settings: TelemetrySettings = parse(&[
            ("APP_LOGGING_OUTPUT_FILE", "/var/log/app.log"),
            ("APP_LOGGING_VERBOSITY", "DEBUG"),
            ("APP_LOGGING_REDACT_KEYS", "[a, b]"),
            ("APP_TRACING_ENABLED", "false"),
            ("APP_TRACING_OUTPUT_JAEGER_THRIFT_UDP_NUM_TASKS", "3"),
            (
                "APP_TRACING_SAMPLING_STRATEGY_ACTIVE_SAMPLING_RATIO",
                "0.25",
            ),
        ])
        .unwrap();

        assert!(
            matches!(settings.logging.output, LogOutput::File(path) if path.ends_with("app.log"))
        );
        assert!(matches!(settings.logging.verbosity, LogVerbosity::Debug));
        assert_eq!(settings.logging.redact_keys, ["a", "b"]);
        assert!(!settings.tracing.enabled);

        #[allow(irrefutable_let_patterns)]
        let TracesOutput::JaegerThriftUdp(output) = settings.tracing.output else {
            panic!("unexpected traces output");
        };
        assert_eq!(output.num_tasks, 3);
        assert_eq!(output.max_batch_size, 100);

        let SamplingStrategy::Active(sampling) = settings.tracing.sampling_strategy else {
            panic!("unexpected sampling strategy");
        };
        assert_eq!(sampling.sampling_ratio, 0.25);
    }
}
