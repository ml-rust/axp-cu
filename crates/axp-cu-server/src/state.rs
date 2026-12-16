use std::sync::Arc;

use axp_core::StateProvider;
use axp_cu_core::{
    A11yReader, CompactA11ySnapshot, CuError, PixelFormat, RawFrame, ScreenCapture,
    compute_a11y_delta, format_compact_lines, format_delta_lines,
};
use axp_cu_reactive::{
    OcrEngine, SceneConfig, SceneInput, analyze_scene, candidates_from_a11y, candidates_from_ocr,
    merge_candidates,
};
use axp_proto::{StateEntry, StateSummary};
use serde::Serialize;
use serde_json::json;

use crate::a11y_cache::A11yCache;
use crate::media::MediaCache;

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
    scene: Option<Arc<dyn StateProvider>>,
}

impl<B: A11yReader + Send + Sync + 'static> DesktopA11yProvider<B> {
    pub(crate) fn new(cache: Arc<A11yCache<B>>) -> Self {
        Self { cache, scene: None }
    }

    pub(crate) fn with_scene(mut self, scene: Arc<dyn StateProvider>) -> Self {
        self.scene = Some(scene);
        self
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
        if uri == SCENE_URI || uri.starts_with("desktop://scene?") {
            return self.scene.as_ref()?.read(uri);
        }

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

const SCENE_URI: &str = "desktop://scene";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SceneFormat {
    Lines,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OcrMode {
    Auto,
    On,
    Off,
}

fn parse_scene_uri(uri: &str) -> Option<(SceneFormat, OcrMode)> {
    let (base, query) = match uri.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (uri, None),
    };
    if base != SCENE_URI {
        return None;
    }
    let Some(q) = query else {
        return Some((SceneFormat::Lines, OcrMode::Auto));
    };
    if q.is_empty() {
        return Some((SceneFormat::Lines, OcrMode::Auto));
    }
    let mut format: Option<SceneFormat> = None;
    let mut ocr: Option<OcrMode> = None;
    for pair in q.split('&') {
        let (key, val) = pair.split_once('=')?;
        match key {
            "format" => {
                if format.is_some() {
                    return None;
                }
                format = Some(match val {
                    "lines" => SceneFormat::Lines,
                    "json" => SceneFormat::Json,
                    _ => return None,
                });
            }
            "ocr" => {
                if ocr.is_some() {
                    return None;
                }
                ocr = Some(match val {
                    "auto" => OcrMode::Auto,
                    "on" => OcrMode::On,
                    "off" => OcrMode::Off,
                    _ => return None,
                });
            }
            _ => return None,
        }
    }
    Some((
        format.unwrap_or(SceneFormat::Lines),
        ocr.unwrap_or(OcrMode::Auto),
    ))
}

pub(crate) struct DesktopSceneProvider<B: A11yReader + ScreenCapture + Send + Sync + 'static> {
    backend: Arc<B>,
    media_cache: Arc<MediaCache<B>>,
    a11y_cache: Arc<A11yCache<B>>,
    ocr: Option<Arc<dyn OcrEngine>>,
}

impl<B: A11yReader + ScreenCapture + Send + Sync + 'static> DesktopSceneProvider<B> {
    pub(crate) fn new(
        backend: Arc<B>,
        media_cache: Arc<MediaCache<B>>,
        a11y_cache: Arc<A11yCache<B>>,
        ocr: Option<Arc<dyn OcrEngine>>,
    ) -> Self {
        Self {
            backend,
            media_cache,
            a11y_cache,
            ocr,
        }
    }
}

impl<B: A11yReader + ScreenCapture + Send + Sync + 'static> StateProvider
    for DesktopSceneProvider<B>
{
    fn list(&self, prefix: Option<&str>) -> Vec<StateSummary> {
        if prefix.is_some_and(|p| !SCENE_URI.starts_with(p)) {
            return Vec::new();
        }
        vec![StateSummary {
            uri: SCENE_URI.to_string(),
            content_type: "application/json".to_string(),
            revision: self.a11y_cache.latest_seq(),
        }]
    }

    fn read(&self, uri: &str) -> Option<StateEntry> {
        let (format, ocr_mode) = parse_scene_uri(uri)?;

        let backend = Arc::clone(&self.backend);
        let media_cache = Arc::clone(&self.media_cache);
        let a11y_cache = Arc::clone(&self.a11y_cache);
        let ocr = self.ocr.clone();

        let (frame_res, a11y_res, active_window, cursor) =
            match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(|| {
                        handle.block_on(async move {
                            let (frame_res, a11y_res, active_window, cursor) = tokio::join!(
                                media_cache.get_or_refresh(),
                                a11y_cache.get_or_refresh(),
                                backend.active_window(),
                                backend.cursor_state(),
                            );
                            (
                                frame_res,
                                a11y_res,
                                active_window.ok().flatten(),
                                cursor.ok().flatten(),
                            )
                        })
                    })
                }
                _ => {
                    let handle_fut = async move {
                        let (frame_res, a11y_res, active_window, cursor) = tokio::join!(
                            media_cache.get_or_refresh(),
                            a11y_cache.get_or_refresh(),
                            backend.active_window(),
                            backend.cursor_state(),
                        );
                        (
                            frame_res,
                            a11y_res,
                            active_window.ok().flatten(),
                            cursor.ok().flatten(),
                        )
                    };
                    std::thread::spawn(move || {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map(|rt| rt.block_on(handle_fut))
                    })
                    .join()
                    .ok()
                    .and_then(Result::ok)?
                }
            };

        let raw_frame = frame_res.ok().map(|f| RawFrame {
            width: f.width,
            height: f.height,
            format: PixelFormat::Rgb8,
            bytes: (*f.rgb).clone(),
            display: f.display,
        });
        let display = raw_frame.as_ref().and_then(|f| f.display.as_ref());

        let a11y_cands = a11y_res
            .as_ref()
            .map(|a| candidates_from_a11y(a.compact.as_ref(), display))
            .unwrap_or_default();

        let should_ocr = ocr.is_some()
            && raw_frame.is_some()
            && match ocr_mode {
                OcrMode::On => true,
                OcrMode::Off => false,
                OcrMode::Auto => a11y_cands.len() < 3,
            };

        let candidates = if should_ocr {
            if let (Some(ocr_engine), Some(rf)) = (ocr, raw_frame.clone()) {
                let boxes = std::thread::spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok()
                        .and_then(|rt| rt.block_on(ocr_engine.extract_boxes(&rf)).ok())
                })
                .join()
                .ok()
                .flatten()
                .unwrap_or_default();
                let ocr_cands = candidates_from_ocr(&boxes, display);
                merge_candidates(a11y_cands, ocr_cands, 0.5)
            } else {
                a11y_cands
            }
        } else {
            a11y_cands
        };

        let scene = analyze_scene(
            &SceneInput {
                frame: raw_frame.as_ref(),
                dirty_rects: &[],
                active_window: active_window.as_ref(),
                cursor: cursor.as_ref(),
            },
            candidates,
            &SceneConfig::default(),
        );

        let value = match format {
            SceneFormat::Json => {
                serde_json::to_value(&scene).unwrap_or_else(|e| json!({ "error": e.to_string() }))
            }
            SceneFormat::Lines => json!({
                "format": "lines",
                "text": scene.to_compact_lines(12),
                "has_modal": scene.modal_detected,
                "regions": scene.regions.len(),
                "candidates": scene.candidates.len(),
            }),
        };

        Some(StateEntry {
            uri: uri.to_string(),
            content_type: "application/json".to_string(),
            revision: self.a11y_cache.latest_seq(),
            value,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axp_core::StateProvider;
    use axp_cu_core::{
        A11yDelta, A11yNode, A11yReader, A11ySnapshot, BoxFuture, CuResult, PixelFormat, RawFrame,
        ScreenCapture,
    };
    use axp_cu_reactive::OcrEngine;

    use super::{
        A11Y_COMPACT_URI, A11Y_DELTA_URI, A11Y_URI, DesktopA11yProvider, DesktopSceneProvider,
    };
    use crate::a11y_cache::A11yCache;
    use crate::media::MediaCache;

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

    struct MockSceneBackend {
        frame: RawFrame,
        a11y: A11ySnapshot,
    }

    impl ScreenCapture for MockSceneBackend {
        fn capture_screen(
            &self,
        ) -> axp_cu_core::BoxFuture<'_, axp_cu_core::CuResult<axp_cu_core::Screenshot>> {
            let width = self.frame.width;
            let height = self.frame.height;
            Box::pin(async move {
                Ok(axp_cu_core::Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes: Vec::new(),
                    width: Some(width),
                    height: Some(height),
                })
            })
        }

        fn capture_raw(
            &self,
        ) -> axp_cu_core::BoxFuture<'_, axp_cu_core::CuResult<Option<RawFrame>>> {
            let frame = self.frame.clone();
            Box::pin(async move { Ok(Some(frame)) })
        }

        fn cursor_state(
            &self,
        ) -> axp_cu_core::BoxFuture<'_, axp_cu_core::CuResult<Option<axp_cu_core::CursorState>>>
        {
            Box::pin(async { Ok(None) })
        }

        fn active_window(
            &self,
        ) -> axp_cu_core::BoxFuture<'_, axp_cu_core::CuResult<Option<axp_cu_core::WindowInfo>>>
        {
            Box::pin(async {
                Ok(Some(axp_cu_core::WindowInfo {
                    window_id: None,
                    title: "Test App".to_string(),
                    app_name: Some("test".to_string()),
                    pid: None,
                    bounds: Some(axp_cu_core::Rect {
                        x: 0,
                        y: 0,
                        width: 320,
                        height: 180,
                    }),
                    focused: true,
                    coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
                }))
            })
        }
    }

    impl A11yReader for MockSceneBackend {
        fn read_a11y(&self) -> axp_cu_core::BoxFuture<'_, axp_cu_core::CuResult<A11ySnapshot>> {
            let a11y = self.a11y.clone();
            Box::pin(async move { Ok(a11y) })
        }
    }

    struct MockOcrEngine {
        boxes: Vec<axp_cu_reactive::OcrBox>,
    }

    impl OcrEngine for MockOcrEngine {
        fn extract_boxes<'a>(
            &'a self,
            _frame: &'a RawFrame,
        ) -> axp_cu_reactive::BoxFuture<
            'a,
            Result<Vec<axp_cu_reactive::OcrBox>, axp_cu_reactive::GroundingError>,
        > {
            let boxes = self.boxes.clone();
            Box::pin(async move { Ok(boxes) })
        }
    }

    fn make_modal_frame(width: u32, height: u32) -> RawFrame {
        let mut bytes = vec![20u8; (width * height * 3) as usize];
        // Bright centered modal card
        for y in (height / 4)..(3 * height / 4) {
            for x in (width / 4)..(3 * width / 4) {
                let idx = ((y * width + x) * 3) as usize;
                bytes[idx] = 240;
                bytes[idx + 1] = 240;
                bytes[idx + 2] = 240;
            }
        }
        RawFrame {
            width,
            height,
            format: PixelFormat::Rgb8,
            bytes,
            display: None,
        }
    }

    #[test]
    fn desktop_scene_provider_lines_json_modal_and_ocr() {
        let backend = Arc::new(MockSceneBackend {
            frame: make_modal_frame(320, 180),
            a11y: A11ySnapshot {
                nodes: vec![],
                truncated: false,
            },
        });
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let ocr: Arc<dyn OcrEngine> = Arc::new(MockOcrEngine {
            boxes: vec![axp_cu_reactive::OcrBox {
                text: "Accept".to_string(),
                bbox: axp_cu_reactive::BoundingBox {
                    x: 120.0,
                    y: 100.0,
                    width: 60.0,
                    height: 24.0,
                },
                confidence: 0.95,
            }],
        });

        let provider = DesktopSceneProvider::new(backend, media_cache, a11y_cache, Some(ocr));

        let lines_entry = provider.read("desktop://scene").expect("lines");
        assert_eq!(lines_entry.value["format"], "lines");
        assert_eq!(lines_entry.value["has_modal"], true);
        assert_eq!(lines_entry.value["candidates"], 1);

        let json_entry = provider.read("desktop://scene?format=json").expect("json");
        assert_eq!(json_entry.value["modal_detected"], true);
        assert_eq!(
            json_entry.value["candidates"].as_array().map(Vec::len),
            Some(1)
        );

        let ocr_off_entry = provider.read("desktop://scene?ocr=off").expect("ocr=off");
        assert_eq!(ocr_off_entry.value["candidates"], 0);
    }

    #[test]
    fn desktop_a11y_provider_routes_scene_uri() {
        let backend = Arc::new(MockSceneBackend {
            frame: make_modal_frame(320, 180),
            a11y: A11ySnapshot {
                nodes: vec![],
                truncated: false,
            },
        });
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));

        let without_scene = DesktopA11yProvider::new(Arc::clone(&a11y_cache));
        assert!(without_scene.read("desktop://scene").is_none());

        let scene_provider = Arc::new(DesktopSceneProvider::new(
            backend,
            media_cache,
            Arc::clone(&a11y_cache),
            None,
        ));
        let with_scene = DesktopA11yProvider::new(a11y_cache).with_scene(scene_provider);
        let entry = with_scene
            .read("desktop://scene")
            .expect("scene routed through desktop provider");
        assert_eq!(entry.value["format"], "lines");
        assert_eq!(entry.value["has_modal"], true);
    }
}
