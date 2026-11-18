#![cfg_attr(doc, doc = include_str!("../README.md"))]

pub mod bang;
pub mod cli;
pub mod config;

use std::borrow::Cow;
use std::time::Duration;

use anyhow::{Context as _, Result};
use memchr::memchr;
use tokio::time::interval;
use tracing::{debug, error, info, warn};

use crate::bang::Bang;
use crate::config::AppState;

/// Get the bang command from the query.
/// this is the first '!' that is not preceded by a non-space character and
/// followed by a space.
#[must_use]
pub fn get_bang(query: &str) -> Option<&str> {
    let bytes = query.as_bytes();
    let len = bytes.len();

    // Fast path for short queries
    if len < 2 {
        return None;
    }

    // Check for bang at start (common case)
    if bytes[0] == b'!' {
        let mut end = 1;
        while end < len && bytes[end] != b' ' {
            end += 1;
        }
        // Valid bang needs at least one character after '!'
        if end > 1 {
            return Some(&query[0..end]);
        }
    }

    let mut offset = 0;

    while let Some(pos) = memchr(b'!', &bytes[offset..]) {
        let i = offset + pos;
        // must be preceded by a space
        if i > 0 && bytes[i - 1] == b' ' {
            // skip if nothing or space right after '!'
            if i + 1 < len && bytes[i + 1] != b' ' {
                // find next space (or end of slice)
                let end = memchr(b' ', &bytes[i + 1..]).map_or(len, |e| i + 1 + e);
                return Some(&query[i..end]);
            }
        }
        offset = i + 1;
    }

    None
}

#[must_use]
pub fn resolve(app_state: &AppState, query: &str) -> String {
    let bang = get_bang(query);
    let key_lower = bang.map(|bang| bang[1..].to_ascii_lowercase());

    let (url_template, matched_bang) = app_state.with_inner(|state| {
        if let Some(key) = &key_lower
            && let Some(template) = state.bang_cache.get(key)
        {
            return (template.clone(), bang);
        }

        (state.config.default_search.clone(), None)
    });

    let Some(bang) = matched_bang else {
        return url_template.replace("{}", &urlencoding::encode(query));
    };

    let replaced = query.replacen(bang, "", 1);
    let search_term = replaced.trim();
    let mut encoded_term = urlencoding::encode(search_term);

    if encoded_term.contains("%2F") {
        encoded_term = Cow::from(encoded_term.replace("%2F", "/"));
    }

    if url_template.contains("{{{s}}}") {
        return url_template.replace("{{{s}}}", &encoded_term);
    }

    let mut result = String::with_capacity(url_template.len() + encoded_term.len());
    result.push_str(&url_template);
    result.push_str(&encoded_term);
    result
}

pub async fn periodic_update(app_state: AppState) {
    const NORMAL_INTERVAL_SECS: u64 = 12 * 60 * 60;
    let mut update_interval = interval(Duration::from_secs(NORMAL_INTERVAL_SECS));
    let mut backoff_minutes: u8 = 0;

    #[expect(
        clippy::infinite_loop,
        reason = "This is intended to run indefinitely in the background"
    )]
    loop {
        update_interval.tick().await;

        match update_bangs(&app_state, false).await {
            Ok(()) => {
                info!("Updated bang commands successfully");
                if backoff_minutes != 0 {
                    backoff_minutes = 0;
                    update_interval = interval(Duration::from_secs(NORMAL_INTERVAL_SECS));
                }
            },
            Err(e) => {
                error!("Failed to update bang commands: {e}");
                backoff_minutes = (backoff_minutes + 1).min(30);
                update_interval = interval(Duration::from_mins(u64::from(backoff_minutes)));
                // first tick is always immediately
                update_interval.tick().await;
            },
        }
    }
}

/// Update the bang cache with the latest bang commands.
///
/// # Errors
/// If it fails to update the bang cache.
pub async fn update_bangs(app_state: &AppState, skip_cache: bool) -> Result<()> {
    let cache_path = std::env::temp_dir().join("bang-cache.json");
    let cache_age_limit = Duration::from_hours(12);

    if !skip_cache
        && let Ok(metadata) = std::fs::metadata(&cache_path)
        && let Ok(modified) = metadata.modified()
        && modified.elapsed()? < cache_age_limit
        && let Ok(contents) = std::fs::read_to_string(&cache_path)
    {
        let bang_entries: Vec<Bang> = serde_json::from_str(&contents)?;
        debug!("Bang cache is up to date.");
        update_cache(bang_entries, app_state);
        return Ok(());
    }

    let bangs_url = app_state.with_inner(|state| state.config.bangs_url.clone());
    let response = async {
        reqwest::Client::new()
            .get(bangs_url)
            .timeout(Duration::from_secs(30))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await
    }
    .await;
    let response = match response {
        Ok(response) => response,
        Err(error) if skip_cache => {
            let contents = std::fs::read_to_string(cache_path).with_context(|| {
                format!("Upstream request failed: {error}; failed to read bang cache")
            })?;
            let bang_entries: Vec<Bang> = serde_json::from_str(&contents)
                .with_context(|| format!("Upstream request failed: {error}; invalid bang cache"))?;
            warn!("Upstream request failed: {error}; reusing cached bang commands");
            update_cache(bang_entries, app_state);
            return Ok(());
        },
        Err(error) => return Err(error.into()),
    };
    let bang_entries: Vec<Bang> = serde_json::from_str(&response)?;

    std::fs::write(cache_path, &response)?;
    update_cache(bang_entries, app_state);
    Ok(())
}

/// Update the bang cache with the provided bang commands.
fn update_cache(bang_entries: Vec<Bang>, app_state: &AppState) {
    app_state.with_inner_mut(|state| {
        let cache = &mut state.bang_cache;
        cache.clear();
        for bang in bang_entries {
            cache.insert(bang.trigger, bang.url_template);
        }
        if let Some(bangs) = &state.config.bangs {
            for bang in bangs {
                cache.insert(bang.trigger.clone(), bang.url_template.clone());
            }
        }
    });
    debug!("Bang commands updated successfully.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    fn test_bangs() -> Vec<Bang> {
        serde_json::from_str(
            r#"[
            {"t":"g","u":"https://www.google.com/search?q={{{s}}}"},
            {"t":"gh","u":"https://github.com/search?utf8=%E2%9C%93&q="},
            {"t":"yt","u":"https://www.youtube.com/results?search_query={{{s}}}"}
        ]"#,
        )
        .expect("valid test bangs")
    }

    #[test]
    fn refresh_uses_current_custom_bangs_from_shared_state() {
        let state = AppState::new(AppConfig::default());
        let background_state = state.clone();
        let mut custom = test_bangs().remove(0);
        custom.trigger = "custom".to_string();
        state.with_inner_mut(|inner| inner.config.bangs = Some(vec![custom]));
        update_cache(test_bangs(), &background_state);
        assert_eq!(
            resolve(&state, "!custom example"),
            "https://www.google.com/search?q=example"
        );

        let mut replacement = test_bangs().remove(0);
        replacement.url_template = "https://new.example/?q={{{s}}}".to_string();
        state.with_inner_mut(|inner| inner.config.bangs = Some(vec![replacement]));
        update_cache(test_bangs(), &background_state);

        assert_eq!(
            resolve(&state, "!g example"),
            "https://new.example/?q=example"
        );
        assert!(
            state.with_inner(|inner| !inner.bang_cache.contains_key("custom")),
            "removed custom bangs must not survive refresh"
        );
    }

    #[tokio::test]
    async fn test_get_bang() {
        // Valid bang queries
        assert_eq!(get_bang("!gh search term"), Some("!gh"));
        assert_eq!(get_bang("search !gh term"), Some("!gh"));
        assert_eq!(get_bang("!gh"), Some("!gh"));
        assert_eq!(get_bang("!multi-word"), Some("!multi-word"));
        assert_eq!(get_bang("  !gh search"), Some("!gh"));
        assert_eq!(get_bang("!g rust programming"), Some("!g"));

        // Invalid bang queries
        assert_eq!(get_bang("search!gh term"), None); // No space before !
        assert_eq!(get_bang("search! gh term"), None); // Space after !
        assert_eq!(get_bang("!"), None); // Single ! is not a bang
        assert_eq!(get_bang(""), None); // Empty string
        assert_eq!(get_bang("no bang here"), None); // No bang
        assert_eq!(get_bang("a!!gh"), None); // No space before !
    }

    #[tokio::test]
    async fn test_resolve_with_bang() {
        let app_state = AppState::new(AppConfig::default());
        update_cache(test_bangs(), &app_state);

        // Test with template that has {{{s}}}
        let result = resolve(&app_state, "!g rust programming");
        assert_eq!(result, "https://www.google.com/search?q=rust%20programming");

        // Test with template that doesn't have {{{s}}}
        let result = resolve(&app_state, "!gh rust programming");
        assert_eq!(
            result,
            "https://github.com/search?utf8=%E2%9C%93&q=rust%20programming"
        );

        // Test with bang at different position
        let result = resolve(&app_state, "rust !yt programming");
        assert_eq!(
            result,
            "https://www.youtube.com/results?search_query=rust%20%20programming"
        );
    }

    #[tokio::test]
    async fn test_resolve_without_bang() {
        let app_state = AppState::new(AppConfig::default());

        // Test with no bang
        let result = resolve(&app_state, "rust programming");
        assert_eq!(
            result,
            app_state.with_inner(|state| {
                state
                    .config
                    .default_search
                    .replace("{}", "rust%20programming")
            })
        );

        // Test with non-matching bang
        let result = resolve(&app_state, "!nonexistent rust programming");
        assert_eq!(
            result,
            app_state.with_inner(|state| {
                state
                    .config
                    .default_search
                    .replace("{}", "%21nonexistent%20rust%20programming")
            })
        );
    }

    #[tokio::test]
    async fn test_resolve_edge_cases() {
        let app_state = AppState::new(AppConfig::default());
        update_cache(test_bangs(), &app_state);

        // Empty query
        let result = resolve(&app_state, "");
        assert_eq!(
            result,
            app_state.with_inner(|state| { state.config.default_search.replace("{}", "") })
        );

        // URL encoding special chars
        let result = resolve(&app_state, "!g c++ & rust/wasm");
        assert_eq!(
            result,
            "https://www.google.com/search?q=c%2B%2B%20%26%20rust/wasm"
        );

        // Only a bang with no search term
        let result = resolve(&app_state, "!g");
        assert_eq!(result, "https://www.google.com/search?q=");
    }
}
