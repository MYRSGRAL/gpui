use std::borrow::Cow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;
use std::sync::Arc;

use schemars::{JsonSchema, json_schema};

/// An OpenType feature tag: four ASCII letters or digits, such as `calt`.
#[derive(Clone, Copy, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct FontFeatureTag([u8; 4]);

impl FontFeatureTag {
    /// Contextual alternates, which many programming fonts draw ligatures with.
    pub const CALT: Self = Self::expect_valid(*b"calt");

    /// Parses `tag`, returning `None` unless it is four ASCII letters or digits.
    pub const fn new(tag: [u8; 4]) -> Option<Self> {
        let [a, b, c, d] = tag;
        if a.is_ascii_alphanumeric()
            && b.is_ascii_alphanumeric()
            && c.is_ascii_alphanumeric()
            && d.is_ascii_alphanumeric()
        {
            Some(Self(tag))
        } else {
            None
        }
    }

    /// Parses a tag known at compile time, failing to compile if it is invalid.
    pub const fn expect_valid(tag: [u8; 4]) -> Self {
        match Self::new(tag) {
            Some(tag) => tag,
            None => panic!("an OpenType feature tag is four ASCII letters or digits"),
        }
    }

    /// The tag's four bytes, in the order they are written.
    pub const fn to_bytes(self) -> [u8; 4] {
        self.0
    }
}

impl AsRef<str> for FontFeatureTag {
    fn as_ref(&self) -> &str {
        // SAFETY: every constructor checks that the tag is ASCII.
        unsafe { str::from_utf8_unchecked(&self.0) }
    }
}

impl fmt::Display for FontFeatureTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_ref())
    }
}

impl fmt::Debug for FontFeatureTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_ref(), f)
    }
}

/// The error returned when a string is not an OpenType feature tag.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidFontFeatureTag(String);

impl fmt::Display for InvalidFontFeatureTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} is not an OpenType feature tag of four ASCII letters or digits",
            self.0
        )
    }
}

impl std::error::Error for InvalidFontFeatureTag {}

impl FromStr for FontFeatureTag {
    type Err = InvalidFontFeatureTag;

    fn from_str(tag: &str) -> Result<Self, Self::Err> {
        tag.as_bytes()
            .try_into()
            .ok()
            .and_then(Self::new)
            .ok_or_else(|| InvalidFontFeatureTag(tag.to_owned()))
    }
}

enum FontFeaturesRepr {
    Empty,
    Single([(FontFeatureTag, u32); 1]),
    Shared(Arc<Box<[(FontFeatureTag, u32)]>>),
}

impl Clone for FontFeaturesRepr {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::Single(pair) => Self::Single(*pair),
            Self::Shared(features) => Self::Shared(Arc::clone(features)),
        }
    }
}

enum FontFeaturesBuilder {
    Empty,
    Single((FontFeatureTag, u32)),
    Shared(Vec<(FontFeatureTag, u32)>),
}

impl FontFeaturesBuilder {
    #[inline]
    fn push(&mut self, feature: (FontFeatureTag, u32), remaining_hint: usize) {
        match self {
            Self::Empty => *self = Self::Single(feature),
            Self::Single(first) => {
                let mut list = Vec::with_capacity(remaining_hint.saturating_add(2));
                list.push(*first);
                list.push(feature);
                *self = Self::Shared(list);
            }
            Self::Shared(list) => list.push(feature),
        }
    }

    #[inline]
    fn finish(self) -> FontFeatures {
        match self {
            Self::Empty => FontFeatures(FontFeaturesRepr::Empty),
            Self::Single(feature) => FontFeatures(FontFeaturesRepr::Single([feature])),
            Self::Shared(list) => {
                FontFeatures(FontFeaturesRepr::Shared(Arc::new(list.into_boxed_slice())))
            }
        }
    }
}

/// The OpenType features that can be configured for a given font.
pub struct FontFeatures(FontFeaturesRepr);

impl Clone for FontFeatures {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Default for FontFeatures {
    #[inline]
    fn default() -> Self {
        Self(FontFeaturesRepr::Empty)
    }
}

impl PartialEq for FontFeatures {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (FontFeaturesRepr::Empty, FontFeaturesRepr::Empty) => true,
            (FontFeaturesRepr::Single(a), FontFeaturesRepr::Single(b)) => a == b,
            (FontFeaturesRepr::Shared(a), FontFeaturesRepr::Shared(b)) => {
                Arc::ptr_eq(a, b) || **a == **b
            }
            _ => false,
        }
    }
}

impl Eq for FontFeatures {}

impl Hash for FontFeatures {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.tag_value_list().hash(state);
    }
}

impl FontFeatures {
    /// Sets each feature to its value, such as 0 to disable it and 1 to enable it.
    pub fn new(features: impl IntoIterator<Item = (FontFeatureTag, u32)>) -> Self {
        let mut iter = features.into_iter();
        let mut builder = FontFeaturesBuilder::Empty;
        while let Some(feature) = iter.next() {
            builder.push(feature, iter.size_hint().0);
        }
        builder.finish()
    }

    /// Disables `calt`.
    #[inline]
    pub fn disable_ligatures() -> Self {
        Self(FontFeaturesRepr::Single([(FontFeatureTag::CALT, 0)]))
    }

    /// Get the tag name list of the font OpenType features
    /// only enabled or disabled features are returned
    #[inline]
    pub fn tag_value_list(&self) -> &[(FontFeatureTag, u32)] {
        match &self.0 {
            FontFeaturesRepr::Empty => &[],
            FontFeaturesRepr::Single(pair) => pair.as_slice(),
            FontFeaturesRepr::Shared(features) => features,
        }
    }

    /// Returns whether the `calt` feature is enabled.
    ///
    /// Returns `None` if the feature is not present.
    #[inline]
    pub fn is_calt_enabled(&self) -> Option<bool> {
        match &self.0 {
            FontFeaturesRepr::Empty => None,
            FontFeaturesRepr::Single([(feature, value)]) => {
                (*feature == FontFeatureTag::CALT).then_some(*value != 0)
            }
            FontFeaturesRepr::Shared(features) => features
                .iter()
                .rfind(|(feature, _)| *feature == FontFeatureTag::CALT)
                .map(|(_, value)| *value != 0),
        }
    }
}

impl fmt::Debug for FontFeatures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("FontFeatures");
        for (tag, value) in self.tag_value_list() {
            debug.field(tag.as_ref(), value);
        }

        debug.finish()
    }
}

enum ParsedFeatureValue {
    Skip,
    Value(u32),
    Invalid(serde_json::Number),
}

impl<'de> serde::Deserialize<'de> for ParsedFeatureValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FeatureValueVisitor;

        impl<'de> serde::de::Visitor<'de> for FeatureValueVisitor {
            type Value = ParsedFeatureValue;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a boolean, number, or null")
            }

            fn visit_bool<E>(self, enable: bool) -> Result<Self::Value, E> {
                Ok(ParsedFeatureValue::Value(u32::from(enable)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                if let Ok(value) = u32::try_from(value) {
                    Ok(ParsedFeatureValue::Value(value))
                } else {
                    Ok(ParsedFeatureValue::Invalid(serde_json::Number::from(value)))
                }
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                if let Ok(value) = u32::try_from(value) {
                    Ok(ParsedFeatureValue::Value(value))
                } else {
                    Ok(ParsedFeatureValue::Invalid(serde_json::Number::from(value)))
                }
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(ParsedFeatureValue::Invalid)
                    .ok_or_else(|| E::custom("invalid float"))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedFeatureValue::Skip)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedFeatureValue::Skip)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                deserializer.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(FeatureValueVisitor)
    }
}

struct FeatureTagKey(Result<FontFeatureTag, InvalidFontFeatureTag>);

impl<'de> serde::Deserialize<'de> for FeatureTagKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FeatureTagKeyVisitor;

        impl serde::de::Visitor<'_> for FeatureTagKeyVisitor {
            type Value = FeatureTagKey;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a font feature tag")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(FeatureTagKey(value.parse()))
            }
        }

        deserializer.deserialize_str(FeatureTagKeyVisitor)
    }
}

impl<'de> serde::Deserialize<'de> for FontFeatures {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{MapAccess, Visitor};

        struct FontFeaturesVisitor;

        impl<'de> Visitor<'de> for FontFeaturesVisitor {
            type Value = FontFeatures;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a map of font features")
            }

            fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut builder = FontFeaturesBuilder::Empty;

                while let Some((FeatureTagKey(tag), value)) =
                    access.next_entry::<FeatureTagKey, ParsedFeatureValue>()?
                {
                    let tag = match tag {
                        Ok(tag) => tag,
                        Err(error) => {
                            log::error!("Incorrect font feature tag: {error}");
                            continue;
                        }
                    };
                    let value = match value {
                        ParsedFeatureValue::Skip => continue,
                        ParsedFeatureValue::Value(value) => value,
                        ParsedFeatureValue::Invalid(value) => {
                            log::error!(
                                "Incorrect font feature value {value} for feature tag {tag}"
                            );
                            continue;
                        }
                    };
                    builder.push((tag, value), access.size_hint().unwrap_or(0));
                }

                Ok(builder.finish())
            }
        }

        let features = deserializer.deserialize_map(FontFeaturesVisitor)?;
        Ok(features)
    }
}

impl serde::Serialize for FontFeatures {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let features = self.tag_value_list();
        let mut map = serializer.serialize_map(Some(features.len()))?;

        for (tag, value) in features {
            map.serialize_entry(tag.as_ref(), value)?;
        }

        map.end()
    }
}

impl JsonSchema for FontFeatures {
    fn schema_name() -> Cow<'static, str> {
        "FontFeatures".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        json_schema!({
            "type": "object",
            "patternProperties": {
                "^[0-9a-zA-Z]{4}$": {
                    "type": ["boolean", "integer"],
                    "minimum": 0,
                    "maximum": u32::MAX,
                    "multipleOf": 1
                }
            },
            "additionalProperties": false
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;

    #[test]
    fn feature_tags_are_four_ascii_letters_or_digits() {
        assert_eq!("ss01".parse(), Ok(FontFeatureTag(*b"ss01")));
        for invalid in ["", "cal", "calt ", "cal-", "caltt", "ca\u{e9}"] {
            assert!(invalid.parse::<FontFeatureTag>().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn deserializing_skips_out_of_range_feature_values() {
        let features: FontFeatures = serde_json::from_str(
            r#"{"calt":4294967296,"ss01":4294967297,"cv01":4294967295,"liga":true}"#,
        )
        .expect("valid feature map");
        assert_eq!(
            features.tag_value_list(),
            [
                (FontFeatureTag(*b"cv01"), u32::MAX),
                (FontFeatureTag(*b"liga"), 1)
            ]
        );
    }

    #[test]
    fn deserializing_skips_invalid_tags() {
        let features: FontFeatures =
            serde_json::from_str(r#"{"calt": false, "cal-": true, "ss01": 2}"#).unwrap();
        assert_eq!(
            features.tag_value_list(),
            [(FontFeatureTag::CALT, 0), (FontFeatureTag(*b"ss01"), 2)]
        );
        assert_eq!(
            serde_json::to_string(&features).unwrap(),
            r#"{"calt":0,"ss01":2}"#
        );
    }

    #[test]
    fn inline_and_shared_representations_preserve_semantics_and_size() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<FontFeatures>(), 16);
        assert_eq!(size_of::<Option<FontFeatures>>(), size_of::<FontFeatures>());

        let empty_default = FontFeatures::default();
        let empty_new = FontFeatures::new([]);
        let empty_de: FontFeatures = serde_json::from_str(
            r#"{"cal-": true, "ss01": null, "tnum": -1, "liga": 1.5, "cv01": 4294967296}"#,
        )
        .unwrap();
        let float_int: FontFeatures = serde_json::from_str(r#"{"calt": 1.0}"#).unwrap();
        assert_eq!(
            serde_json::Number::from_f64(1.0).unwrap().to_string(),
            "1.0"
        );
        assert_eq!(empty_default, empty_new);
        assert_eq!(empty_default, empty_de);
        assert_eq!(empty_default, float_int);
        assert!(empty_default.tag_value_list().is_empty());
        assert_eq!(empty_default.is_calt_enabled(), None);
        assert_eq!(serde_json::to_string(&empty_default).unwrap(), "{}");

        let single_lig = FontFeatures::disable_ligatures();
        let single_new = FontFeatures::new([(FontFeatureTag::CALT, 0)]);
        let single_de: FontFeatures = serde_json::from_str(r#"{"\u0063alt": false}"#).unwrap();
        let single_val: FontFeatures =
            serde_json::from_value(serde_json::json!({ "calt": false })).unwrap();
        assert_eq!(single_lig, single_new);
        assert_eq!(single_lig, single_de);
        assert_eq!(single_lig, single_val);
        assert_eq!(single_lig.tag_value_list(), [(FontFeatureTag::CALT, 0)]);
        assert_eq!(single_lig.is_calt_enabled(), Some(false));
        assert_eq!(serde_json::to_string(&single_lig).unwrap(), r#"{"calt":0}"#);

        let tnum = FontFeatureTag::expect_valid(*b"tnum");
        let single_tnum = FontFeatures::new([(tnum, 1)]);
        let single_tnum_de: FontFeatures =
            serde_json::from_str(r#"{"calt": 4294967296, "tnum": 1}"#).unwrap();
        assert_eq!(single_tnum, single_tnum_de);
        assert_ne!(single_lig, single_tnum);
        assert_ne!(empty_default, single_tnum);
        assert_eq!(single_tnum.is_calt_enabled(), None);
        assert!(serde_json::from_str::<FontFeatures>(r#"{"tnum": "bad"}"#).is_err());

        let shared_a = FontFeatures::new([(FontFeatureTag::CALT, 1), (tnum, 1)]);
        let shared_b = FontFeatures::new([(FontFeatureTag::CALT, 1), (tnum, 1)]);
        let shared_clone = shared_a.clone();
        assert_eq!(shared_a, shared_b);
        assert_eq!(shared_a, shared_clone);
        assert_ne!(shared_a, single_tnum);
        assert_eq!(shared_a.is_calt_enabled(), Some(true));

        for features in [&empty_default, &single_lig, &single_tnum, &shared_a] {
            let mut h1 = DefaultHasher::new();
            features.hash(&mut h1);
            let mut h2 = DefaultHasher::new();
            features.tag_value_list().hash(&mut h2);
            assert_eq!(h1.finish(), h2.finish());
        }
    }

    #[test]
    fn json_schema_anchors_feature_tag_pattern() {
        let schema = schemars::schema_for!(FontFeatures);
        let patterns = schema
            .get("patternProperties")
            .and_then(|value| value.as_object())
            .expect("FontFeatures schema should define patternProperties");
        let keys: Vec<&str> = patterns.keys().map(String::as_str).collect();
        assert_eq!(keys, ["^[0-9a-zA-Z]{4}$"]);
        assert_eq!(
            schema.get("additionalProperties"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[test]
    fn is_calt_enabled_treats_any_nonzero_value_as_enabled() {
        let single = FontFeatures::new([(FontFeatureTag::CALT, 2)]);
        assert_eq!(single.is_calt_enabled(), Some(true));

        let single_json: FontFeatures = serde_json::from_str(r#"{"calt": 2}"#).unwrap();
        assert_eq!(single_json.is_calt_enabled(), Some(true));

        let tnum = FontFeatureTag::expect_valid(*b"tnum");
        let shared = FontFeatures::new([(tnum, 1), (FontFeatureTag::CALT, 2)]);
        assert_eq!(shared.is_calt_enabled(), Some(true));
    }

    #[test]
    fn is_calt_enabled_uses_last_duplicate_entry() {
        let off_then_on = FontFeatures::new([(FontFeatureTag::CALT, 0), (FontFeatureTag::CALT, 1)]);
        assert_eq!(off_then_on.is_calt_enabled(), Some(true));

        let on_then_off = FontFeatures::new([(FontFeatureTag::CALT, 1), (FontFeatureTag::CALT, 0)]);
        assert_eq!(on_then_off.is_calt_enabled(), Some(false));

        let off_then_two =
            FontFeatures::new([(FontFeatureTag::CALT, 0), (FontFeatureTag::CALT, 2)]);
        assert_eq!(off_then_two.is_calt_enabled(), Some(true));

        let tnum = FontFeatureTag::expect_valid(*b"tnum");
        let two_tnum_off = FontFeatures::new([
            (FontFeatureTag::CALT, 2),
            (tnum, 1),
            (FontFeatureTag::CALT, 0),
        ]);
        assert_eq!(two_tnum_off.is_calt_enabled(), Some(false));

        let json_off_then_on: FontFeatures =
            serde_json::from_str(r#"{"calt": false, "calt": true}"#).unwrap();
        assert_eq!(json_off_then_on.is_calt_enabled(), Some(true));

        let json_on_then_off: FontFeatures =
            serde_json::from_str(r#"{"calt": 1, "calt": 0}"#).unwrap();
        assert_eq!(json_on_then_off.is_calt_enabled(), Some(false));

        let json_off_then_two: FontFeatures =
            serde_json::from_str(r#"{"calt": false, "calt": 2}"#).unwrap();
        assert_eq!(json_off_then_two.is_calt_enabled(), Some(true));
    }
}
