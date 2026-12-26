//! SQLite registry format 1. Only accepted provider inputs cross this boundary.
use super::Config;
use crate::{
    catalog::{CacheLifetime, CreditPricing},
    output::{ImageEncoding, ImageField, ImageLimits, ResponseMapping},
    pricing::advertised::{PricingConfig, PricingFormat},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn serialize_pricing<S: Serializer>(
    value: &Option<PricingConfig>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Wire<'a> {
        source: &'a str,
        format: &'a PricingFormat,
        #[serde(skip_serializing_if = "Option::is_none")]
        key: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: &'a Option<String>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        usd_as_usdc: bool,
    }
    value
        .as_ref()
        .map(|p| Wire {
            source: &p.source,
            format: &p.format,
            key: &p.key,
            unit: &p.unit,
            usd_as_usdc: p.usd_as_usdc,
        })
        .serialize(serializer)
}

fn is_base64(value: &&ImageEncoding) -> bool {
    matches!(value, ImageEncoding::Base64)
}

fn serialize_mappings<S: Serializer>(
    value: &BTreeMap<String, ResponseMapping>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct ImageWire<'a> {
        pointer: &'a str,
        #[serde(skip_serializing_if = "is_base64")]
        encoding: &'a ImageEncoding,
        #[serde(skip_serializing_if = "Option::is_none")]
        mime_type: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mime_pointer: &'a Option<String>,
    }
    #[derive(Serialize)]
    struct MappingWire<'a> {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageWire<'a>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        omit: &'a Vec<String>,
    }
    let map: BTreeMap<&str, MappingWire<'_>> = value
        .iter()
        .map(|(name, mapping)| {
            (
                name.as_str(),
                MappingWire {
                    images: mapping
                        .images
                        .iter()
                        .map(|img: &ImageField| ImageWire {
                            pointer: &img.pointer,
                            encoding: &img.encoding,
                            mime_type: &img.mime_type,
                            mime_pointer: &img.mime_pointer,
                        })
                        .collect(),
                    omit: &mapping.omit,
                },
            )
        })
        .collect();
    map.serialize(serializer)
}

const V1_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const V1_HELP_BYTES: usize = 4 * 1024 * 1024;
const V1_SPEC_BYTES: usize = 32 * 1024 * 1024;
const V1_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const V1_TOTAL_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const V1_MAX_IMAGES: usize = 4;

pub(super) fn serialize<S: Serializer>(cfg: &Config, serializer: S) -> Result<S::Ok, S::Error> {
    if cfg.cover_traffic.is_some() || cfg.http_cache_enabled || cfg.use_recommended_tools {
        return Err(serde::ser::Error::custom("unprepared accepted provider"));
    }
    Settings::from(cfg.clone()).serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Config, D::Error> {
    Settings::deserialize(de)?
        .into_config()
        .map_err(serde::de::Error::custom)
}

fn is_empty_object(value: &Value) -> bool {
    value.as_object().is_some_and(|map| map.is_empty())
}
fn is_indefinite(value: &CacheLifetime) -> bool {
    *value == CacheLifetime::Indefinite
}
fn is_true(value: &bool) -> bool {
    *value
}
fn is_default_response(n: &usize) -> bool {
    *n == V1_RESPONSE_BYTES
}
fn is_default_help(n: &usize) -> bool {
    *n == V1_HELP_BYTES
}
fn is_default_spec(n: &usize) -> bool {
    *n == V1_SPEC_BYTES
}
fn is_default_image(n: &usize) -> bool {
    *n == V1_IMAGE_BYTES
}
fn is_default_total(n: &usize) -> bool {
    *n == V1_TOTAL_IMAGE_BYTES
}
fn is_default_images(n: &usize) -> bool {
    *n == V1_MAX_IMAGES
}

#[derive(PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Limits {
    #[serde(skip_serializing_if = "is_default_image")]
    max_image_bytes: usize,
    #[serde(skip_serializing_if = "is_default_total")]
    max_total_bytes: usize,
    #[serde(skip_serializing_if = "is_default_images")]
    max_images: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_image_bytes: V1_IMAGE_BYTES,
            max_total_bytes: V1_TOTAL_IMAGE_BYTES,
            max_images: V1_MAX_IMAGES,
        }
    }
}
fn is_default_limits(value: &Limits) -> bool {
    *value == Limits::default()
}

#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    #[serde(skip_serializing_if = "is_indefinite")]
    catalog_cache_ttl_seconds: CacheLifetime,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reliability_tags: Vec<crate::provider_status::ReliabilityTag>,
    #[serde(skip_serializing_if = "String::is_empty")]
    reliability_note: String,
    #[serde(
        skip_serializing_if = "BTreeMap::is_empty",
        serialize_with = "serialize_mappings"
    )]
    response_mappings: BTreeMap<String, ResponseMapping>,
    #[serde(skip_serializing_if = "is_default_limits")]
    image_limits: Limits,
    #[serde(skip_serializing_if = "Option::is_none")]
    cover_traffic_enabled: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    allow_http1: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    allow_tls12: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    x402_version: Option<crate::payment::X402Version>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_timeout_seconds: Option<f64>,
    #[serde(skip_serializing_if = "is_default_response")]
    max_response_bytes: usize,
    #[serde(skip_serializing_if = "is_default_help")]
    max_help_bytes: usize,
    #[serde(skip_serializing_if = "is_default_spec")]
    max_spec_bytes: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    relay_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_url_extension: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recommended_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include_operations: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_operations: Vec<String>,
    #[serde(skip_serializing_if = "is_true")]
    prefer_post: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_tags: Vec<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_pricing"
    )]
    pricing: Option<PricingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_pricing: Option<CreditPricing>,
    #[serde(skip_serializing_if = "is_empty_object")]
    overrides: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    additional_properties: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    help_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_description_chars: Option<usize>,
    // Legacy fields written by pre-persisted-settings `main` registries;
    // tolerated on read for automatic upgrade and omitted on save.
    #[serde(default, skip_serializing)]
    http_cache_enabled: bool,
    #[serde(default, skip_serializing)]
    use_recommended_tools: bool,
    #[serde(default, skip_serializing, rename = "cover_traffic")]
    _cover_traffic: Option<()>,
    #[serde(default, skip_serializing)]
    pricing_key: Option<String>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            catalog_cache_ttl_seconds: CacheLifetime::Indefinite,
            reliability_tags: Vec::new(),
            reliability_note: String::new(),
            response_mappings: BTreeMap::new(),
            image_limits: Limits::default(),
            cover_traffic_enabled: None,
            allow_http1: false,
            allow_tls12: false,
            x402_version: None,
            read_timeout_seconds: None,
            max_response_bytes: V1_RESPONSE_BYTES,
            max_help_bytes: V1_HELP_BYTES,
            max_spec_bytes: V1_SPEC_BYTES,
            spec: String::new(),
            relay_format: None,
            name: None,
            description: None,
            base_url: None,
            operation_url_extension: None,
            prefix: None,
            include: Vec::new(),
            exclude: Vec::new(),
            include_tools: Vec::new(),
            exclude_tools: Vec::new(),
            recommended_tools: Vec::new(),
            include_operations: Vec::new(),
            exclude_operations: Vec::new(),
            prefer_post: true,
            tags: Vec::new(),
            exclude_tags: Vec::new(),
            pricing: None,
            credit_pricing: None,
            overrides: json!({}),
            additional_properties: None,
            instructions_text: None,
            help_url: None,
            max_description_chars: None,
            http_cache_enabled: false,
            use_recommended_tools: false,
            _cover_traffic: None,
            pricing_key: None,
        }
    }
}
impl From<ImageLimits> for Limits {
    fn from(v: ImageLimits) -> Self {
        let ImageLimits {
            max_image_bytes,
            max_total_bytes,
            max_images,
        } = v;
        Self {
            max_image_bytes,
            max_total_bytes,
            max_images,
        }
    }
}
impl From<Limits> for ImageLimits {
    fn from(v: Limits) -> Self {
        let Limits {
            max_image_bytes,
            max_total_bytes,
            max_images,
        } = v;
        Self {
            max_image_bytes,
            max_total_bytes,
            max_images,
        }
    }
}
impl From<Config> for Settings {
    fn from(v: Config) -> Self {
        let Config {
            // Runtime-only fields excluded from persistence.
            allow_empty_selection: _,
            selection_notices: _,
            discovery_source: _,
            cache_revisions: _,
            relay_fallback: _,
            wait_for_startup_socks: _,
            catalog_cache_force_refresh: _,
            catalog_pricing_refresh: _,
            catalog_pricing_expires: _,
            http_cache_directory: _,
            http_cache_direct_warm_target: _,
            // Unprepared provider fields rejected by serialize().
            http_cache_enabled: _,
            use_recommended_tools: _,
            cover_traffic: _,
            catalog_cache_ttl_seconds,
            reliability_tags,
            reliability_note,
            response_mappings,
            image_limits,
            cover_traffic_enabled,
            allow_http1,
            allow_tls12,
            x402_version,
            read_timeout_seconds,
            max_response_bytes,
            max_help_bytes,
            max_spec_bytes,
            spec,
            relay_format,
            name,
            description,
            base_url,
            operation_url_extension,
            prefix,
            include,
            exclude,
            include_tools,
            exclude_tools,
            recommended_tools,
            include_operations,
            exclude_operations,
            prefer_post,
            tags,
            exclude_tags,
            pricing,
            credit_pricing,
            overrides,
            additional_properties,
            instructions_text,
            help_url,
            max_description_chars,
        } = v;
        Self {
            catalog_cache_ttl_seconds,
            reliability_tags,
            reliability_note,
            response_mappings,
            image_limits: image_limits.into(),
            cover_traffic_enabled,
            allow_http1,
            allow_tls12,
            x402_version,
            read_timeout_seconds,
            max_response_bytes,
            max_help_bytes,
            max_spec_bytes,
            spec,
            relay_format,
            name,
            description,
            base_url,
            operation_url_extension,
            prefix,
            include,
            exclude,
            include_tools,
            exclude_tools,
            recommended_tools,
            include_operations,
            exclude_operations,
            prefer_post,
            tags,
            exclude_tags,
            pricing,
            credit_pricing,
            overrides,
            additional_properties,
            instructions_text,
            help_url,
            max_description_chars,
            http_cache_enabled: false,
            use_recommended_tools: false,
            _cover_traffic: None,
            pricing_key: None,
        }
    }
}
impl Settings {
    fn into_config(self) -> Result<Config, &'static str> {
        let Self {
            catalog_cache_ttl_seconds,
            reliability_tags,
            reliability_note,
            response_mappings,
            image_limits,
            cover_traffic_enabled,
            allow_http1,
            allow_tls12,
            x402_version,
            read_timeout_seconds,
            max_response_bytes,
            max_help_bytes,
            max_spec_bytes,
            spec,
            relay_format,
            name,
            description,
            base_url,
            operation_url_extension,
            prefix,
            include,
            exclude,
            include_tools,
            exclude_tools,
            recommended_tools,
            include_operations,
            exclude_operations,
            prefer_post,
            tags,
            exclude_tags,
            mut pricing,
            credit_pricing,
            overrides,
            additional_properties,
            instructions_text,
            help_url,
            max_description_chars,
            http_cache_enabled,
            use_recommended_tools,
            _cover_traffic: _,
            pricing_key,
        } = self;
        if http_cache_enabled || use_recommended_tools {
            return Err("unprepared accepted provider");
        }
        if let Some(key) = pricing_key {
            if pricing.is_some() || key.trim().is_empty() {
                return Err("invalid legacy pricing_key");
            }
            pricing = Some(PricingConfig {
                source: "catalog".into(),
                format: PricingFormat::PaymentInfo,
                key: Some(key),
                unit: None,
                usd_as_usdc: false,
            });
        }
        Ok(Config {
            catalog_cache_ttl_seconds,
            reliability_tags,
            reliability_note,
            response_mappings,
            image_limits: image_limits.into(),
            cover_traffic_enabled,
            allow_http1,
            allow_tls12,
            x402_version,
            read_timeout_seconds,
            max_response_bytes,
            max_help_bytes,
            max_spec_bytes,
            spec,
            relay_format,
            name,
            description,
            base_url,
            operation_url_extension,
            prefix,
            include,
            exclude,
            include_tools,
            exclude_tools,
            recommended_tools,
            include_operations,
            exclude_operations,
            prefer_post,
            tags,
            exclude_tags,
            pricing,
            credit_pricing,
            overrides,
            additional_properties,
            instructions_text,
            help_url,
            max_description_chars,
            http_cache_enabled: false,
            use_recommended_tools: false,
            cover_traffic: None,
            ..Config::default()
        })
    }
}
