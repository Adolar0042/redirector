use std::env;
use std::fmt::Write as _;
use std::process::{Command, Stdio, exit};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect};
use heck::ToTitleCase as _;
use redirector::config::{AppState, append_file_config, reload_config};
use redirector::{BANG_CACHE, resolve};
use reqwest::Client;
use reqwest::header::HOST;
use serde::Deserialize;
use tokio::time::sleep;
use tracing::{debug, error, info};

static FAVICON: &[u8] = include_bytes!("../res/icon64.png");

#[derive(Debug, Deserialize)]
pub struct SearchParams {
    #[serde(rename = "q")]
    query: Option<String>,
}

pub async fn favicon() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    (StatusCode::OK, headers, FAVICON)
}

/// Handler function that extracts the `q` parameter and redirects accordingly
pub async fn handler(
    Query(params): Query<SearchParams>,
    State(app_state): State<AppState>,
) -> Redirect {
    params.query.map_or_else(
        || Redirect::to("/bangs"),
        |query| {
            let start = Instant::now();
            let redirect_url = resolve(&app_state.get_config(), &query);
            debug!("Request completed in {:?}", start.elapsed());
            info!("Redirecting '{query}' to '{redirect_url}'.");
            Redirect::to(&redirect_url)
        },
    )
}

pub async fn list_bangs(State(app_state): State<AppState>) -> Html<String> {
    let pkg_name = env!("CARGO_PKG_NAME").to_title_case();
    let mut html = String::from(
        "<style>:root { background: #181818; color: #ffffff; font-family: monospace; } table { \
         border-collapse: collapse; width: auto; } table th { text-align: left; padding: 1rem 0; \
         font-size: 1.25rem; width: auto; } table tr { border-bottom: #ffffff10 solid 2px; } \
         table tr:nth-child(2n) { background: #161616; } table tr:nth-child(2n+1) { background: \
         #181818; } table td, table th { padding: 0px 8px; } table td:nth-of-type(2) { word-wrap: \
         anywhere; }</style><html>",
    );
    html += format!(r#"<head><meta charset="UTF-8"><meta name="viewport" content="width=device-width, initial-scale=1.0"><link rel="search" type="application/opensearchdescription+xml" title="{pkg_name}" href="/opensearch.xml"/><link rel="icon" type="image/png" href="/favicon.ico"/><title>Bang Commands</title></head><body><h1>Bang Commands</h1>"#).as_str();

    if let Some(bangs) = &app_state.get_config().bangs {
        html.push_str("<h2>Configured Bangs</h2><table><th>Abbr.</th><th>Trigger</th><th>URL</th>");
        for bang in bangs {
            write!(
                html,
                "<tr><td><strong>{:?}</strong></td><td>{}</td><td>{}</td></tr>",
                bang.short_name, bang.trigger, bang.url_template
            )
            .expect("Failed to write to HTML string");
        }
        html.push_str("</table>");
    }

    html.push_str("<h2>Active Bangs</h2><table><th>Trigger</th><th>URL</th>");
    for (trigger, url_template) in BANG_CACHE.read().iter() {
        write!(
            html,
            "<tr><td><strong>{trigger}</strong></td><td>{url_template}</td></tr>"
        )
        .expect("Failed to write to HTML string");
    }
    html.push_str("</ul></body></html>");
    Html(html)
}

pub async fn opensearch(
    State(app_state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let pkg_name = env!("CARGO_PKG_NAME");
    let pkg_description = env!("CARGO_PKG_DESCRIPTION");
    let app_config = app_state.get_config();
    let app_ip = format!("{}:{}", app_config.ip, app_config.port);
    let host = headers
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or(&app_ip);
    let opensearch_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription
  xmlns="http://a9.com/-/spec/opensearch/1.1/"
  xmlns:moz="http://www.mozilla.org/2006/browser/search/">
  <ShortName>{}</ShortName>
  <Description>{}</Description>
  <InputEncoding>UTF-8</InputEncoding>
  <Image height="64" width="64" type="image/png">/favicon.ico</Image>
  <Url type="text/html" method="GET" template="http://{}/?q={{searchTerms}}" />
  <Url type="application/x-suggestions+json" method="GET" template="http://{}/suggest?q={{searchTerms}}" />
</OpenSearchDescription>"#,
        pkg_name.to_title_case(),
        pkg_description,
        host,
        host,
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/opensearchdescription+xml"),
    );
    (StatusCode::OK, headers, opensearch_xml)
}

pub async fn suggestions_proxy(
    Query(params): Query<SearchParams>,
    State(app_state): State<AppState>,
) -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );

    if let Some(query) = params.query {
        let suggest_api_url = app_state
            .get_config()
            .search_suggestions
            .replace("{}", &query);

        match Client::new().get(&suggest_api_url).send().await {
            Ok(response) => {
                if let Ok(json) = response.json::<serde_json::Value>().await {
                    return (StatusCode::OK, headers, Json(json));
                }
            },
            Err(e) => {
                error!("Failed to fetch suggestions from search suggestion API: {e}");
            },
        }
    }

    (
        StatusCode::INTERNAL_SERVER_ERROR,
        headers,
        Json(serde_json::json!([])),
    )
}

// endpoint to add a new bang to the config file
pub async fn add_bang(
    Query(params): Query<redirector::bang::Bang>,
    State(app_state): State<AppState>,
) -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );

    let mut config = app_state.config.write();
    if let Some(bangs) = &mut config.bangs {
        append_file_config(params.clone());
        bangs.push(params.clone());
        if let Some(mut cache) = BANG_CACHE.try_write() {
            cache.insert(params.trigger, params.url_template);
        }
        return (
            StatusCode::OK,
            headers,
            Json(serde_json::json!({ "status": "success" })),
        );
    }
    drop(config);

    (
        StatusCode::BAD_REQUEST,
        headers,
        Json(serde_json::json!({ "status": "failed" })),
    )
}

pub async fn reload(State(app_state): State<AppState>) -> impl IntoResponse {
    let res = reload_config(&app_state).await;
    match res {
        Ok(()) => (StatusCode::OK, "Reloaded successfully! (•‿•)".into()),
        Err(e) => {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to reload: {e}"),
            )
        },
    }
}

pub async fn restart() -> impl IntoResponse {
    tokio::spawn(async {
        // give the HTTP response a moment to go out
        sleep(Duration::from_millis(50)).await;

        // collect the current executable path and args
        let exe = env::current_exe().expect("failed to get current exe");
        let args: Vec<String> = env::args().skip(1).collect();
        Command::new(exe)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn new process");
        exit(0);
    });

    (
        StatusCode::OK,
        "Server is restarting shortly, see you soon ( ´ ▽ ` )ﾉ",
    )
}
