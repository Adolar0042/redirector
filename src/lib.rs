#![cfg_attr(doc, doc = include_str!("../README.md"))]

pub mod bang;
pub mod cli;
pub mod config;

use std::borrow::Cow;
use std::time::Duration;

use anyhow::{Context as _, Result};
use memchr::{memchr, memchr_iter};
use tokio::time::interval;
use tracing::{debug, error, info, warn};

use crate::bang::Bang;
use crate::config::AppState;
const NORMAL_INTERVAL: u64 = 12;

/// Get the first bang token starting at the beginning of the query or after an
/// ASCII space. The token must contain a character after `!` and ends at the
/// next ASCII space or the end of the query.
#[must_use]
#[inline]
pub fn get_bang(query: &str) -> Option<&str> {
    let bytes = query.as_bytes();
    let len = bytes.len();

    // Fast path for short queries
    if len < 2 {
        return None;
    }

    // Check for bang at start (common case)
    if bytes[0] == b'!' && bytes[1] != b' ' {
        // Keep short tokens on a scalar path with just one loop bound, then
        // switch to the vectorized search if the token extends past it.
        let prefix_end = len.min(16);
        let mut end = 2;
        while end < prefix_end && bytes[end] != b' ' {
            end += 1;
        }
        if end == 16 {
            end = memchr(b' ', &bytes[end..]).map_or(len, |position| end + position);
        }
        return Some(&query[..end]);
    }

    for position in memchr_iter(b'!', &bytes[1..]) {
        let start = position + 1;
        if bytes[position] == b' ' && start + 1 < len && bytes[start + 1] != b' ' {
            let end = memchr(b' ', &bytes[start + 1..]).map_or(len, |end| start + 1 + end);
            return Some(&query[start..end]);
        }
    }

    None
}

#[must_use]
pub fn resolve(app_state: &AppState, query: &str) -> String {
    let bang = get_bang(query);
    let key_lower = bang.map(|bang| {
        let key = &bang[1..];
        // A non-short-circuiting reduction can vectorize for long keys
        let uppercase = key.bytes().fold(0_u8, |mask, byte| {
            mask | u8::from(byte.is_ascii_uppercase())
        });
        if uppercase != 0 {
            Cow::Owned(key.to_ascii_lowercase())
        } else {
            Cow::Borrowed(key)
        }
    });

    app_state.with_inner(|state| {
        if let (Some(bang), Some(key)) = (bang, key_lower.as_deref())
            && let Some(template) = state.bang_cache.get(key)
        {
            return render_template(template, search_terms(query, bang), true);
        }

        render_template(&state.config.default_search, [query, ""], false)
    })
}

/// Return borrowed slices whose concatenation is the trimmed query with the
/// first occurrence of `bang` removed. The removed occurrence need not be at a
/// valid bang boundary, matching `replacen`'s first-substring behavior.
///
/// # Panics
/// Panics if `bang` does not occur in `query`.
fn search_terms<'a>(query: &'a str, bang: &str) -> [&'a str; 2] {
    let (before, after) = query.split_once(bang).expect("bang occurs in query");
    let mut before = before.trim_start();
    let mut after = after.trim_end();
    // Together these are trim() on the concatenation, without copying it.
    if before.is_empty() {
        after = after.trim_start();
    }
    if after.is_empty() {
        before = before.trim_end();
    }
    [before, after]
}

/// Render a URL template, encoding the concatenated `terms` directly into the
/// output.
///
/// Bang templates replace every `{{{s}}}` placeholder and preserve slashes in
/// the terms. If no placeholder exists, the encoded terms are appended instead.
/// Default-search templates replace every `{}` placeholder, encode slashes, and
/// remain unchanged if no placeholder exists.
fn render_template(template: &str, search_terms: [&str; 2], is_bang: bool) -> String {
    let placeholder = if is_bang { "{{{s}}}" } else { "{}" };
    // Reserve for the worst-case encoding so ordinary single-placeholder
    // templates need only the output allocation, including Unicode queries.
    let mut result =
        String::with_capacity(template.len() + 3 * (search_terms[0].len() + search_terms[1].len()));
    let mut end = 0;
    for (start, matched) in template.match_indices(placeholder) {
        result.push_str(&template[end..start]);
        for term in search_terms {
            append_encoded(&mut result, term, is_bang);
        }
        end = start + matched.len();
    }
    result.push_str(&template[end..]);
    if end == 0 && is_bang {
        for term in search_terms {
            append_encoded(&mut result, term, true);
        }
    }
    result
}

/// Append the URL-encoded `term` directly to `result`, without an
/// intermediate encoded string. When `preserve_slashes` is true, leave `/`
/// unescaped while encoding each slash-delimited segment normally.
fn append_encoded(result: &mut String, term: &str, preserve_slashes: bool) {
    if preserve_slashes {
        let mut parts = term.split('/');
        urlencoding::Encoded(parts.next().unwrap_or_default()).append_to(result);
        for part in parts {
            result.push('/');
            urlencoding::Encoded(part).append_to(result);
        }
    } else {
        urlencoding::Encoded(term).append_to(result);
    }
}

pub async fn periodic_update(app_state: AppState) {
    let mut update_interval = interval(Duration::from_hours(NORMAL_INTERVAL));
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
                    update_interval = interval(Duration::from_hours(NORMAL_INTERVAL));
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
    let cache_age_limit = Duration::from_hours(NORMAL_INTERVAL);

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
