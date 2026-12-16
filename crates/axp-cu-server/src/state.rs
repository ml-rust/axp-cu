use std::sync::Arc;

use axp_core::StateProvider;
use axp_cu_core::{
    A11yReader, CompactA11ySnapshot, CuError, compute_a11y_delta, format_compact_lines,
    format_delta_lines,
};
use axp_proto::{StateEntry, StateSummary};
use serde::Serialize;
use serde_json::json;

use crate::a11y_cache::A11yCache;

const A11Y_URI: &str = "desktop://a11y";
const A11Y_COMPACT_URI: &str = "desktop://a11y/compact";
const A11Y_DELTA_URI: &str = "desktop://a11y/delta";
const LISTED_URIS: [&str; 3] = [A11Y_URI, A11Y_COMPACT_URI, A11Y_DELTA_URI];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum A11yFormat {
    Json,
    Lines,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum A11yRoute {
    Raw,
    Compact {
        format: A11yFormat,
    },
    Delta {
        since: Option<u64>,
        format: A11yFormat,
    },
}

#[derive(Serialize)]
struct CompactStatePayload<'a> {
    seq: u64,
    #[serde(flatten)]
    snapshot: &'a CompactA11ySnapshot,
}

fn parse_query_params(query: &str, allow_since: bool) -> Option<(Option<u64>, A11yFormat)> {
    if query.is_empty() {
        return Some((None, A11yFormat::Json));
    }
    let mut since: Option<u64> = None;
    let mut format: Option<A11yFormat> = None;
    for pair in query.split('&') {
        let (key, val) = pair.split_once('=')?;
        match key {
            "since" if allow_since => {
                if since.is_some() || val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                since = Some(val.parse::<u64>().ok()?);
            }
            "format" => {
                if format.is_some() {
                    return None;
                }
                format = Some(match val {
                    "json" => A11yFormat::Json,
                    "lines" => A11yFormat::Lines,
                    _ => return None,
                });
            }
            _ => return None,
        }
    }
    Some((since, format.unwrap_or(A11yFormat::Json)))
}

fn parse_a11y_uri(uri: &str) -> Option<A11yRoute> {
    let (base, query) = match uri.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (uri, None),
    };
    match base {
        A11Y_URI if query.is_none() => Some(A11yRoute::Raw),
        A11Y_COMPACT_URI => {
            let (_, format) = match query {
                Some(q) => parse_query_params(q, false)?,
                None => (None, A11yFormat::Json),
            };
            Some(A11yRoute::Compact { format })
        }
        A11Y_DELTA_URI => {
            let (since, format) = match query {
                Some(q) => parse_query_params(q, true)?,
                None => (None, A11yFormat::Json),
            };
            Some(A11yRoute::Delta { since, format })
        }
        _ => None,
    }
}

pub(crate) struct DesktopA11yProvider<B: A11yReader + Send + Sync + 'static> {
    cache: Arc<A11yCache<B>>,
}

impl<B: A11yReader + Send + Sync + 'static> DesktopA11yProvider<B> {
    pub(crate) fn new(cache: Arc<A11yCache<B>>) -> Self {
        Self { cache }
    }
}

impl<B: A11yReader + Send + Sync + 'static> StateProvider for DesktopA11yProvider<B> {
    fn list(&self, prefix: Option<&str>) -> Vec<StateSummary> {
        let revision = self.cache.latest_seq();
        LISTED_URIS
            .iter()
            .filter(|uri| prefix.is_none_or(|p| uri.starts_with(p)))
            .map(|uri| StateSummary {
                uri: (*uri).to_string(),
                content_type: "application/json".to_string(),
                revision,
            })
            .collect()
    }

    fn read(&self, uri: &str) -> Option<StateEntry> {
        let route = parse_a11y_uri(uri)?;

        let fetched = if let Some(cached) = self.cache.try_get_fresh() {
            Ok(cached)
        } else {
            let cache = Arc::clone(&self.cache);
            let read_fut = async move { cache.get_or_refresh().await };
            match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(|| handle.block_on(read_fut))
                }
                Ok(_) => std::thread::spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt.block_on(read_fut),
                        Err(err) => Err(CuError::Backend(err.to_string())),
                    }
                })
                .join()
                .unwrap_or_else(|_| {
                    Err(CuError::Backend("a11y reader thread panicked".to_string()))
                }),
                Err(_) => match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(read_fut),
                    Err(err) => Err(CuError::Backend(err.to_string())),
                },
            }
        };

        let curr = match fetched {
            Ok(curr) => curr,
            Err(err) => {
                return Some(StateEntry {
                    uri: uri.to_string(),
                    content_type: "application/json".to_string(),
                    revision: self.cache.latest_seq(),
                    value: json!({ "error": err.to_string(), "nodes": [] }),
                });
            }
        };

        let value = match route {
            A11yRoute::Raw => serde_json::to_value(curr.raw.as_ref()),
            A11yRoute::Compact {
                format: A11yFormat::Json,
            } => serde_json::to_value(CompactStatePayload {
                seq: curr.seq,
                snapshot: curr.compact.as_ref(),
            }),
            A11yRoute::Compact {
                format: A11yFormat::Lines,
            } => Ok(json!({
                "seq": curr.seq,
                "format": "lines",
                "text": format_compact_lines(curr.compact.as_ref()),
            })),
            A11yRoute::Delta { since, format } => {
                let prev_owned = since.and_then(|s| {
                    if s == curr.seq {
                        None
                    } else {
                        self.cache.snapshot_by_seq(s)
                    }
                });
                let prev_ref = if since == Some(curr.seq) {
                    Some(curr.compact.as_ref())
                } else {
                    prev_owned.as_ref().map(|p| p.compact.as_ref())
                };
                let delta = compute_a11y_delta(prev_ref, curr.compact.as_ref(), curr.seq, since);
                match format {
                    A11yFormat::Json => serde_json::to_value(&delta),
                    A11yFormat::Lines => Ok(json!({
                        "seq": delta.seq,
                        "format": "lines",
                        "unchanged": delta.unchanged,
                        "text": format_delta_lines(&delta),
                    })),
                }
            }
        }
        .unwrap_or_else(|e| json!({ "error": e.to_string(), "nodes": [] }));

        Some(StateEntry {
            uri: uri.to_string(),
            content_type: "application/json".to_string(),
            revision: curr.seq,
            value,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axp_core::StateProvider;
    use axp_cu_core::{A11yDelta, A11yNode, A11yReader, A11ySnapshot, BoxFuture, CuResult};

    use super::{A11Y_COMPACT_URI, A11Y_DELTA_URI, A11Y_URI, DesktopA11yProvider};
    use crate::a11y_cache::A11yCache;

    struct MockA11yBackend {
        snapshot: Mutex<A11ySnapshot>,
        reads: AtomicUsize,
    }

    impl MockA11yBackend {
        fn new(snapshot: A11ySnapshot) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                reads: AtomicUsize::new(0),
            }
        }

        fn set_snapshot(&self, snapshot: A11ySnapshot) {
            *self.snapshot.lock().expect("mock snapshot lock") = snapshot;
        }

        fn read_count(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    impl A11yReader for MockA11yBackend {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
            Box::pin(async move {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(self.snapshot.lock().expect("mock snapshot lock").clone())
            })
        }
    }

    fn node(role: &str, name: &str, text: &str, x: i32, y: i32) -> A11yNode {
        A11yNode {
            role: role.to_string(),
            name: name.to_string(),
            text: text.to_string(),
            x,
            y,
            w: 80,
            h: 24,
        }
    }

    #[test]
    fn list_advertises_all_three_uris_and_respects_prefix() {
        let backend = Arc::new(MockA11yBackend::new(A11ySnapshot {
            nodes: vec![node("push-button", "Save", "", 10, 10)],
            truncated: false,
        }));
        let cache = Arc::new(A11yCache::new(backend));
        let provider = DesktopA11yProvider::new(cache);

        let all = provider.list(None);
        let uris: Vec<&str> = all.iter().map(|s| s.uri.as_str()).collect();
        assert_eq!(uris, vec![A11Y_URI, A11Y_COMPACT_URI, A11Y_DELTA_URI]);

        let sub = provider.list(Some("desktop://a11y/"));
        let sub_uris: Vec<&str> = sub.iter().map(|s| s.uri.as_str()).collect();
        assert_eq!(sub_uris, vec![A11Y_COMPACT_URI, A11Y_DELTA_URI]);

        assert!(provider.list(Some("other://")).is_empty());
    }

    #[test]
    fn reads_raw_compact_and_delta_unchanged_incremental_and_evicted() {
        let snap1 = A11ySnapshot {
            nodes: vec![
                node("push-button", "Save", "", 10, 10),
                node("entry", "Search", "v1", 10, 100),
                node("label", "Decorative", "ignored in compact", 10, 200),
            ],
            truncated: false,
        };
        let backend = Arc::new(MockA11yBackend::new(snap1));
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let provider = DesktopA11yProvider::new(Arc::clone(&cache));

        // 1. Raw URI preserves all nodes (backwards-compatible) and warms cache.
        let raw_entry = provider.read(A11Y_URI).expect("raw entry");
        assert_eq!(raw_entry.revision, 1);
        let raw_snap: A11ySnapshot =
            serde_json::from_value(raw_entry.value).expect("deserialize raw snapshot");
        assert_eq!(raw_snap.nodes.len(), 3);
        assert_eq!(backend.read_count(), 1);

        // 2. Compact URI hits warm sync fast-path (no extra backend read) and filters non-interactive.
        let compact_entry = provider.read(A11Y_COMPACT_URI).expect("compact entry");
        assert_eq!(compact_entry.revision, 1);
        assert_eq!(compact_entry.value["seq"], 1);
        assert_eq!(compact_entry.value["total_nodes"], 2);
        assert_eq!(
            compact_entry.value["nodes"]
                .as_array()
                .expect("nodes array")
                .len(),
            2
        );
        assert_eq!(backend.read_count(), 1);

        // 3. Delta without since returns full_reset.
        let delta_reset_entry = provider.read(A11Y_DELTA_URI).expect("delta full reset");
        let delta_reset: A11yDelta =
            serde_json::from_value(delta_reset_entry.value).expect("deserialize reset delta");
        assert!(delta_reset.full_reset);
        assert!(!delta_reset.unchanged);
        assert_eq!(delta_reset.seq, 1);
        assert_eq!(delta_reset.since_seq, None);
        assert_eq!(delta_reset.added.len(), 2);

        // 4. Delta with since=1 when current seq==1 returns unchanged.
        let delta_same_entry = provider
            .read("desktop://a11y/delta?since=1")
            .expect("delta unchanged");
        let delta_same: A11yDelta =
            serde_json::from_value(delta_same_entry.value).expect("deserialize unchanged delta");
        assert!(delta_same.unchanged);
        assert!(!delta_same.full_reset);
        assert_eq!(delta_same.seq, 1);
        assert_eq!(delta_same.since_seq, Some(1));
        assert!(delta_same.added.is_empty());
        assert!(delta_same.changed.is_empty());
        assert!(delta_same.removed.is_empty());
        assert_eq!(delta_same.total_nodes, 2);

        // 5. Mutate tree (Search text changed, Save removed, Export added) and invalidate.
        backend.set_snapshot(A11ySnapshot {
            nodes: vec![
                node("entry", "Search", "v2", 10, 100),
                node("push-button", "Export", "", 300, 10),
            ],
            truncated: false,
        });
        cache.invalidate_and_prefetch();

        let delta_inc_entry = provider
            .read("desktop://a11y/delta?since=1")
            .expect("delta incremental");
        assert_eq!(delta_inc_entry.revision, 2);
        let delta_inc: A11yDelta =
            serde_json::from_value(delta_inc_entry.value).expect("deserialize incremental delta");
        assert!(!delta_inc.unchanged);
        assert!(!delta_inc.full_reset);
        assert_eq!(delta_inc.seq, 2);
        assert_eq!(delta_inc.since_seq, Some(1));
        assert_eq!(delta_inc.added.len(), 1);
        assert_eq!(delta_inc.added[0].name, "Export");
        assert_eq!(delta_inc.changed.len(), 1);
        assert_eq!(delta_inc.changed[0].name, "Search");
        assert_eq!(delta_inc.changed[0].text, "v2");
        assert_eq!(delta_inc.removed.len(), 1);
        assert_eq!(delta_inc.total_nodes, 2);

        // 6. Evict seq=1 by pushing 18 more distinct snapshots, then request since=1 -> full_reset.
        for i in 3..=20u64 {
            backend.set_snapshot(A11ySnapshot {
                nodes: vec![node("push-button", &format!("Step-{i}"), "", 10, 10)],
                truncated: false,
            });
            cache.invalidate_and_prefetch();
            let entry = provider.read(A11Y_COMPACT_URI).expect("advance cache");
            assert_eq!(entry.revision, i);
        }

        let delta_evicted_entry = provider
            .read("desktop://a11y/delta?since=1")
            .expect("delta evicted");
        let delta_evicted: A11yDelta =
            serde_json::from_value(delta_evicted_entry.value).expect("deserialize evicted delta");
        assert!(delta_evicted.full_reset);
        assert!(!delta_evicted.unchanged);
        assert_eq!(delta_evicted.seq, 20);
        assert_eq!(delta_evicted.since_seq, Some(1));
        assert_eq!(delta_evicted.added.len(), 1);
        assert_eq!(delta_evicted.added[0].name, "Step-20");

        // 7. since=0 and bare trailing '?' both yield full_reset with distinct since_seq.
        let delta_zero_entry = provider
            .read("desktop://a11y/delta?since=0")
            .expect("delta since=0");
        let delta_zero: A11yDelta =
            serde_json::from_value(delta_zero_entry.value).expect("deserialize since=0 delta");
        assert!(delta_zero.full_reset);
        assert!(!delta_zero.unchanged);
        assert_eq!(delta_zero.since_seq, Some(0));
        assert_eq!(delta_zero.added.len(), 1);

        let delta_empty_query_entry = provider
            .read("desktop://a11y/delta?")
            .expect("delta empty query");
        let delta_empty_query: A11yDelta = serde_json::from_value(delta_empty_query_entry.value)
            .expect("deserialize empty query delta");
        assert!(delta_empty_query.full_reset);
        assert_eq!(delta_empty_query.since_seq, None);

        // 8. Unknown and malformed URIs return None.
        assert!(provider.read("desktop://other").is_none());
        assert!(provider.read("desktop://a11y/delta?since=abc").is_none());
        assert!(provider.read("desktop://a11y/delta?since=+1").is_none());
        assert!(provider.read("desktop://a11y/delta?since=").is_none());
        assert!(provider.read("desktop://a11y/delta?foo=1").is_none());
        assert!(
            provider
                .read("desktop://a11y/delta?since=1&since=2")
                .is_none()
        );
        assert!(provider.read("desktop://a11y/compact?format=xml").is_none());
        assert!(provider.read("desktop://a11y/compact?since=1").is_none());

        // 9. format=lines works for compact and delta (order-independent query params).
        let compact_lines_entry = provider
            .read("desktop://a11y/compact?format=lines")
            .expect("compact lines");
        assert_eq!(compact_lines_entry.value["format"], "lines");
        assert_eq!(compact_lines_entry.value["seq"], 20);
        let compact_text = compact_lines_entry.value["text"]
            .as_str()
            .expect("text string");
        assert!(compact_text.starts_with("#total="));

        let delta_unchanged = provider
            .read("desktop://a11y/delta?format=lines&since=20")
            .expect("delta lines unchanged");
        assert_eq!(delta_unchanged.value["format"], "lines");
        assert_eq!(delta_unchanged.value["seq"], 20);
        assert_eq!(delta_unchanged.value["unchanged"], true);
        let unchanged_text = delta_unchanged.value["text"].as_str().expect("text string");
        assert_eq!(
            unchanged_text,
            "#seq=20 base=20 unchanged=true full=false +0 ~0 -0"
        );

        let delta_lines_entry = provider
            .read("desktop://a11y/delta?format=lines&since=19")
            .expect("delta lines");
        assert_eq!(delta_lines_entry.value["format"], "lines");
        assert_eq!(delta_lines_entry.value["seq"], 20);
        assert_eq!(delta_lines_entry.value["unchanged"], false);
        let delta_text = delta_lines_entry.value["text"]
            .as_str()
            .expect("text string");
        assert!(delta_text.starts_with("#seq=20 base=19 unchanged=false"));
    }
}
