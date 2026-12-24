//! Complete usage text and fixed document-location probes under the listener owner.
use super::{Manager, directory, import};
use crate::{
    discovery_relay::document::{self, Options, SharedFailure},
    payment::PaidClient,
};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, sync::Arc};

pub const NAME: &str = directory::DETAILS;
// Fixed candidates bound speculative provider traffic, not elapsed work or spending.
const PATHS: &[(&str, &str)] = &[
    ("openapi.json", "openapi"),
    ("api/openapi.json", "openapi"),
    (".well-known/openapi.json", "openapi"),
    ("swagger.json", "openapi"),
    (".well-known/x402", "x402_directory"),
    ("discovery/resources", "x402_directory"),
    ("llms.txt", "documentation"),
    ("llms-full.txt", "documentation"),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    x402_list_id: Option<String>,
    base_url: Option<String>,
    documentation_url: Option<String>,
}
impl Input {
    fn parse(args: &Map<String, Value>) -> Result<Self> {
        ensure!(
            args.len() == 1,
            "provide exactly one of x402_list_id, base_url or documentation_url"
        );
        let input: Self = serde_json::from_value(Value::Object(args.clone()))?;
        match (
            &input.x402_list_id,
            &input.base_url,
            &input.documentation_url,
        ) {
            (Some(slug), None, None) => {
                directory::request(
                    directory::DETAILS,
                    json!({"slug":slug}).as_object().unwrap(),
                )?;
            }
            (None, Some(base), None) => {
                base_url(base)?;
            }
            (None, None, Some(url)) => {
                import::endpoint(url)?;
            }
            _ => {
                anyhow::bail!("provide exactly one of x402_list_id, base_url or documentation_url")
            }
        }
        Ok(input)
    }
}

pub fn schema(x402_list: bool) -> Value {
    let mut schema = json!({"type":"object","properties":{
        "x402_list_id":{"type":"string","minLength":1,"pattern":"\\S","not":{"enum":[".",".."]},"description":"Exact slug returned by x402 List; not a registration ID or Coinbase resource URL."},
        "base_url":{"type":"string","format":"uri","description":"Public HTTPS API base without query, fragment or credentials. Prefer a documented base path. Given https://api.example.com/weather/v2/forecast?city=London, try https://api.example.com/ as a best-effort discovery location; this does not call the resource or prove the API base and can miss docs beneath other paths or hosts."},
        "documentation_url":{"type":"string","format":"uri","description":"Optional public HTTPS usage-document URL. Returns complete UTF-8 plain/Markdown text; rejects HTML/non-text. Query parameters allowed, credentials/fragments forbidden. No linked reading."}
    },"oneOf":[{"required":["base_url"]},{"required":["documentation_url"]}],"additionalProperties":false});
    if x402_list {
        schema["oneOf"]
            .as_array_mut()
            .unwrap()
            .push(json!({"required":["x402_list_id"]}));
    } else {
        schema["properties"]
            .as_object_mut()
            .unwrap()
            .remove("x402_list_id");
    }
    schema
}

fn base_url(raw: &str) -> Result<Url> {
    let url = import::endpoint(raw)?;
    ensure!(url.query().is_none(), "base_url must not contain a query");
    Ok(url)
}

fn candidates(base: &str, website: Option<&str>) -> Result<Vec<(Url, &'static str)>> {
    let mut api = base_url(base)?;
    api.set_path(&format!("{}/", api.path().trim_end_matches('/')));
    let root = api.join("/")?;
    let mut bases = vec![api, root];
    if let Some(website) = website
        && let Ok(url) = base_url(website)
    {
        bases.push(url.join("/")?);
    }
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for base in bases {
        for &(path, kind) in PATHS {
            let url = base.join(path)?;
            import::endpoint(url.as_str())?;
            if seen.insert(url.to_string()) {
                result.push((url, kind));
            }
        }
    }
    Ok(result)
}

impl Manager {
    pub async fn invoke_source_details(
        self: &Arc<Self>,
        owner: &str,
        args: &Map<String, Value>,
    ) -> Result<Value> {
        ensure!(
            self.policy(owner).remote,
            "remote_provider_management_disabled"
        );
        let input = Input::parse(args)?;
        ensure!(
            input.x402_list_id.is_none() || self.policy(owner).has_x402_list(),
            "x402_list_directory_disabled"
        );
        let client = self.document_client(owner)?;
        let (manager, owner, owned_client) = (self.clone(), owner.to_owned(), client.clone());
        client.run_owned(async move {
            if let Some(url) = input.documentation_url {
                return read_document(&owned_client, &url).await;
            }
            let mut possible_payment = false;
            let result = async {
            let mut output = json!({"listing":null,"provider_matches":[],"url_discovery":{
                "status":"completed","results":[],
                "note":"Pass a discovered OpenAPI URL directly to x402_treazury_providers_add_remote, then use x402_treazury_tools_search for schemas."
            }});
            let (base, website) = if let Some(slug) = &input.x402_list_id {
                let result = manager.invoke_directory(&owner, directory::DETAILS, json!({"slug":slug}).as_object().unwrap()).await?;
                possible_payment = result.payment_may_have_occurred;
                if !result.advisories.is_empty() { output["warnings"] = json!(result.advisories); }
                let text = result.text;
                let listing: Value = match crate::strict_json::from_str(&text) {
                    Ok(listing) => listing,
                    Err(_) => {
                        output["listing"] = json!(text);
                        output["url_discovery"]["status"] = json!("directory_response_not_json");
                        return Ok(output);
                    }
                };
                output["listing"] = listing;
                let service = output["listing"].get("data").unwrap_or(&output["listing"]);
                let service = service.get("service").unwrap_or(service);
                let Some(base) = service["base_url"].as_str() else {
                    output["url_discovery"]["status"] = json!("missing_api_base_url");
                    return Ok(output);
                };
                (base.to_owned(), service["website_url"].as_str().map(str::to_owned))
            } else {
                (input.base_url.unwrap(), None)
            };
            if base_url(&base).is_err() {
                output["url_discovery"]["status"] = json!("api_base_url_rejected");
                return Ok(output);
            }
            output["url_discovery"]["base_url"] = json!(base);
            let website_status = match website.as_deref() {
                None => "not_provided",
                Some(url) if base_url(url).is_ok() => "included",
                Some(_) => "rejected_by_url_or_origin_policy",
            };
            output["url_discovery"]["website_status"] = json!(website_status);
            let matched = crate::providers::matching_base(&base)?;
            if !matched.is_empty() {
                output["provider_matches"] = json!(matched.iter().map(|provider| provider.metadata()).collect::<Vec<_>>());
                output["url_discovery"]["status"] = json!("bundled_provider_found");
                output["url_discovery"]["note"] = json!("Exact bundled provider definitions were found; speculative documentation probes were skipped. These are offline configuration matches, not current reachability or live qualification evidence. Use a published specification URL with providers_add_remote; companion matches are not combined automatically.");
                if manager.policy(&owner).local {
                    output["url_discovery"]["note"] = json!("Exact bundled definitions found; use a provider_id with providers_add_local. Companion definitions remain separate choices.");
                }
                return Ok(output);
            }
            let candidates = match candidates(&base, website.as_deref()) {
                Ok(candidates) => candidates,
                Err(_) => {
                    output["url_discovery"]["status"] = json!("candidate_discovery_failed");
                    return Ok(output);
                }
            };
            let identity = if owned_client.has_metadata_payer() {
                None
            } else {
                owned_client.documentation_identity().await.ok()
            };
            // Four in-flight requests bound sockets and document buffers per lookup.
            let probes: Vec<_> = candidates.into_iter().enumerate().map(|(index, (url, kind))| {
                let identity = identity.as_ref();
                let client = &owned_client;
                async move { (index, probe(client, identity, url, kind).await) }
            }).collect();
            let mut results: Vec<_> = stream::iter(probes).buffer_unordered(4).collect().await;
            results.sort_by_key(|(index, _)| *index);
            output["url_discovery"]["results"] = json!(results.into_iter().map(|(_, value)| value).collect::<Vec<_>>());
            Ok(output)
            }.await;
            crate::discovery_relay::document::with_payment_context(possible_payment, result)
                .map_err(crate::output::ObservedPrice::omit)
        }).await?
    }
}

fn options(
    client: &PaidClient,
    identity: Option<&crate::network::IsolationId>,
    url: &str,
    limit: usize,
    setting: &'static str,
) -> Result<Options> {
    let identity = match identity {
        Some(identity) => identity.clone(),
        None => crate::network::IsolationId::discovery(url)?,
    };
    let mut options = Options::new(url, identity, limit, setting);
    options.transport = client.transport();
    Ok(options)
}

#[derive(Debug)]
struct RejectedDocument(&'static str);
impl std::fmt::Display for RejectedDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for RejectedDocument {}

async fn read_document(client: &PaidClient, url: &str) -> Result<Value> {
    let identity = if client.has_metadata_payer() {
        None
    } else {
        client.documentation_identity().await.ok()
    };
    let options = options(
        client,
        identity.as_ref(),
        url,
        client.max_help_bytes(),
        "max_help_bytes",
    )?;
    let mut documentation = json!({"url":url,"provenance":"caller_supplied","content_type":null});
    match document::read(client, &options).await {
        Ok(document) => {
            documentation["http_status"] = json!(document.status.as_u16());
            documentation["content_type"] = json!(content_type(&document.headers));
            let accepted = document.validate(|_, headers, bytes| {
                let mime = content_type(headers);
                if headers.contains_key(reqwest::header::CONTENT_TYPE) && mime.is_none() {
                    return Err(RejectedDocument("non_text").into());
                }
                accepted_document(mime.as_deref(), bytes)
                    .map(str::to_owned)
                    .map_err(|status| RejectedDocument(status).into())
            });
            match accepted {
                Ok(text) => {
                    documentation["status"] = json!(if text.is_empty() { "empty" } else { "ok" });
                    documentation["text"] = json!(text);
                    payment_notice(&mut documentation, document.payment_may_have_occurred);
                }
                Err(error) => usage_failure(&mut documentation, &error),
            }
        }
        Err(error) => usage_failure(&mut documentation, &error),
    }
    Ok(
        json!({"documentation":documentation,"guidance":"Reference documentation only; pass an OpenAPI URL to providers_add_remote to register a provider."}),
    )
}

fn payment_notice(result: &mut Value, possible: bool) {
    if possible {
        result["payment_may_have_occurred"] = json!(true);
    }
}

fn usage_failure(documentation: &mut Value, error: &anyhow::Error) {
    let captured = SharedFailure::capture(error, "documentation request_failed");
    if let Some(status) = captured.status() {
        documentation["http_status"] = json!(status);
    }
    if error.is::<document::IncompleteResponse>() {
        documentation["status"] = json!("http_error");
        documentation["reason"] = json!("documentation partial_response");
    } else if let Some(status) = error.downcast_ref::<RejectedDocument>() {
        documentation["status"] = json!(status.0);
    } else if let Some(limit) = error.downcast_ref::<crate::limits::DownloadLimit>() {
        documentation["status"] = json!("too_large");
        documentation["reason"] =
            json!("documentation max_help_bytes exceeded; complete content rejected");
        documentation["limit_setting"] = json!(limit.setting);
        documentation["limit_bytes"] = json!(limit.limit);
    } else if let Some(status) = captured.rejection_status() {
        documentation["status"] = json!(response_status(status));
    } else {
        documentation["status"] = json!("unreachable");
        documentation["reason"] = json!(match captured.transport() {
            Some("connection_timeout") => "documentation connection_timeout",
            Some("read_inactivity") => "documentation read_inactivity",
            Some("connection") => "documentation connection_failed",
            _ => "documentation request_failed",
        });
    }
    payment_notice(documentation, captured.possible_payment());
}

fn accepted_document<'a>(
    mime: Option<&str>,
    bytes: &'a [u8],
) -> std::result::Result<&'a str, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "invalid_utf8")?;
    if text.contains('\0') {
        return Err("non_text");
    }
    if let Some(mime) = mime {
        let mime = mime.split(';').next().unwrap_or("").trim();
        if !["text/plain", "text/markdown", "text/x-markdown"]
            .iter()
            .any(|accepted| mime.eq_ignore_ascii_case(accepted))
        {
            return Err("non_text");
        }
    }
    let leading = text
        .trim_start()
        .strip_prefix('\u{feff}')
        .unwrap_or(text.trim_start())
        .trim_start();
    if ["<!doctype html", "<html"].iter().any(|prefix| {
        leading
            .as_bytes()
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
            && leading
                .as_bytes()
                .get(prefix.len())
                .is_none_or(|next| next.is_ascii_whitespace() || matches!(next, b'>' | b'/' | b'['))
    }) {
        return Err("non_text");
    }
    Ok(text)
}

fn response_status(status: StatusCode) -> &'static str {
    match status.as_u16() {
        402 => "payment_required",
        401 | 403 => "blocked",
        404 | 410 => "not_found",
        300..=399 => "redirect",
        _ => "http_error",
    }
}
fn content_type(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}
fn failure(error: &anyhow::Error) -> Value {
    let captured = SharedFailure::capture(error, "document request_failed");
    let mut result = if let Some(limit) = error.downcast_ref::<crate::limits::DownloadLimit>() {
        json!({"status":"too_large","reason":limit.to_string()})
    } else if error.is::<document::IncompleteResponse>() {
        json!({"status":"invalid_document","reason":"partial_response"})
    } else if let Some(status) = error.downcast_ref::<RejectedDocument>() {
        json!({"status":status.0})
    } else if let Some(status) = captured.rejection_status() {
        json!({"status":response_status(status)})
    } else {
        let category = match captured.transport() {
            Some("connection_timeout" | "read_inactivity") => "timeout",
            Some("connection") => "connection_failed",
            _ => "request_failed",
        };
        json!({"status":"unreachable","reason":category})
    };
    if let Some(status) = captured.status() {
        result["get_status"] = json!(status);
    }
    payment_notice(&mut result, captured.possible_payment());
    result
}

async fn probe(
    client: &PaidClient,
    identity: Option<&crate::network::IsolationId>,
    url: Url,
    kind: &str,
) -> Value {
    let mut result = json!({"url":url.as_str(),"kind":kind});
    let outcome = inspect(client, identity, &url, kind, &mut result).await;
    if let Err(error) = outcome {
        result
            .as_object_mut()
            .unwrap()
            .extend(failure(&error).as_object().unwrap().clone());
    }
    result
}

async fn inspect(
    client: &PaidClient,
    identity: Option<&crate::network::IsolationId>,
    url: &Url,
    kind: &str,
    result: &mut Value,
) -> Result<()> {
    let (limit, setting) = if kind == "documentation" {
        (client.max_help_bytes(), "max_help_bytes")
    } else {
        (crate::limits::SPEC_BYTES, "max_spec_bytes")
    };
    let mut options = options(client, identity, url.as_str(), limit, setting)?;
    options.kind = match kind {
        "openapi" => document::RequestKind::OpenApiProbe,
        "x402_directory" => document::RequestKind::DirectoryProbe,
        _ => document::RequestKind::DocumentationProbe,
    };
    let document = document::read(client, &options).await?;
    result["get_status"] = json!(document.status.as_u16());
    result["content_type"] = json!(content_type(&document.headers));
    let status = document.validate(|_, headers, bytes| {
        let mime = content_type(headers);
        let status = classify(kind, mime.as_deref(), bytes);
        match status {
            "verified_openapi" | "directory_json_unverified" | "documentation_found" => Ok(status),
            _ => Err(RejectedDocument(status).into()),
        }
    })?;
    result["status"] = json!(status);
    payment_notice(result, document.payment_may_have_occurred);
    Ok(())
}

fn classify(kind: &str, mime: Option<&str>, bytes: &[u8]) -> &'static str {
    if kind == "documentation" {
        let Ok(text) = accepted_document(mime, bytes) else {
            return "invalid_document";
        };
        let trimmed = text.trim_start_matches('\u{feff}').trim();
        return if !trimmed.is_empty() && trimmed.starts_with('#') {
            "documentation_found"
        } else {
            "unverified_candidate"
        };
    }
    let Ok(doc) = crate::strict_json::from_slice::<Value>(bytes) else {
        return "invalid_document";
    };
    if doc["openapi"].as_str().is_some_and(|v| v.starts_with("3."))
        && doc["info"]["title"].is_string()
        && doc["info"]["version"].is_string()
        && doc["paths"].is_object()
    {
        "verified_openapi"
    } else if kind == "x402_directory" && (doc.is_object() || doc.is_array()) {
        "directory_json_unverified"
    } else {
        "unverified_candidate"
    }
}

#[cfg(test)]
mod root_tests {
    use super::*;
    #[test]
    fn interrupted_success_keeps_status_and_cause_for_usage_and_probes() {
        use crate::payment::error::{Cause, ExchangeError};
        let mut facts = ExchangeError::capture(&anyhow::anyhow!("fixture"));
        facts.status = Some(200);
        facts.cause = Cause::Transport("read_inactivity");
        let error = anyhow::Error::new(facts);
        let mut usage = json!({});
        usage_failure(&mut usage, &error);
        assert_eq!(usage["http_status"], 200);
        assert_eq!(usage["status"], "unreachable");
        assert_eq!(usage["reason"], "documentation read_inactivity");
        let probe = failure(&error);
        assert_eq!(probe["get_status"], 200);
        assert_eq!(probe["status"], "unreachable");
        assert_eq!(probe["reason"], "timeout");
    }

    #[test]
    fn ambiguous_paths_never_verify_a_candidate() {
        let bytes =
            br#"{"openapi":"3.0.3","info":{"title":"test","version":"1"},"paths":null,"paths":{}}"#;
        assert_eq!(classify("openapi", None, bytes), "invalid_document");
    }
    #[test]
    fn origin_root_only_probes_fixed_documents() {
        let urls = candidates("https://api.example.com/", None).unwrap();
        assert_eq!(urls.len(), PATHS.len());
        assert_eq!(urls[0].0.as_str(), "https://api.example.com/openapi.json");
        assert!(urls.iter().all(|(url, _)| !url.path().contains("forecast")));
        assert!(
            crate::providers::matching_base("https://api.example.com/")
                .unwrap()
                .is_empty()
        );
    }
}
