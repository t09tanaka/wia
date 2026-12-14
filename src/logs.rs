//! Per-pane ring buffers with a broadcast stream and filtering.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use tokio::sync::broadcast;

use crate::model::{LogCounts, LogEntry, LogLevel, LogSource};

/// Drivers push into this; it is cheap to clone.
pub type LogSink = Arc<LogManager>;

#[derive(Debug)]
pub struct LogManager {
    capacity: usize,
    buffers: Mutex<HashMap<String, VecDeque<LogEntry>>>,
    tx: broadcast::Sender<LogEntry>,
}

/// Which entries a query returns. Every set field must match.
#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    /// Minimum severity.
    pub min_level: Option<LogLevel>,
    /// Only these panes (empty = all).
    pub panes: Vec<String>,
    pub sources: Vec<LogSource>,
    /// Regex matched against the message.
    pub pattern: Option<Regex>,
    /// Only entries newer than this many seconds before `now`.
    pub since_secs: Option<u64>,
    /// Keep only the newest N after filtering.
    pub limit: Option<usize>,
}

impl LogFilter {
    pub fn with_pattern(mut self, pattern: &str) -> Result<Self, regex::Error> {
        self.pattern = Some(Regex::new(pattern)?);
        Ok(self)
    }

    pub fn matches(&self, e: &LogEntry, now: DateTime<Utc>) -> bool {
        if let Some(min) = self.min_level {
            if e.level < min {
                return false;
            }
        }
        if !self.panes.is_empty() && !self.panes.iter().any(|p| p == &e.pane_id) {
            return false;
        }
        if !self.sources.is_empty() && !self.sources.contains(&e.source) {
            return false;
        }
        if let Some(secs) = self.since_secs {
            // A window reaching before the representable range keeps everything.
            let cutoff =
                i64::try_from(secs).ok().and_then(Duration::try_seconds).and_then(|d| now.checked_sub_signed(d));
            if cutoff.is_some_and(|c| e.timestamp < c) {
                return false;
            }
        }
        if let Some(re) = &self.pattern {
            if !re.is_match(&e.message) {
                return false;
            }
        }
        true
    }
}

impl LogManager {
    pub fn new(capacity: usize) -> Arc<Self> {
        let (tx, _) = broadcast::channel(1024);
        Arc::new(Self { capacity: capacity.max(1), buffers: Mutex::new(HashMap::new()), tx })
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn push(&self, entry: LogEntry) {
        {
            let mut bufs = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
            let buf = bufs.entry(entry.pane_id.clone()).or_default();
            if buf.len() >= self.capacity {
                buf.pop_front();
            }
            buf.push_back(entry.clone());
        }
        // No subscribers is fine.
        let _ = self.tx.send(entry);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogEntry> {
        self.tx.subscribe()
    }

    /// Entries matching `filter`, oldest first, merged across panes by timestamp.
    pub fn query(&self, filter: &LogFilter, now: DateTime<Utc>) -> Vec<LogEntry> {
        let bufs = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<LogEntry> =
            bufs.values().flat_map(|b| b.iter()).filter(|e| filter.matches(e, now)).cloned().collect();
        out.sort_by_key(|e| e.timestamp);
        if let Some(limit) = filter.limit {
            if out.len() > limit {
                out.drain(..out.len() - limit);
            }
        }
        out
    }

    pub fn len(&self, pane_id: &str) -> usize {
        let bufs = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        bufs.get(pane_id).map_or(0, VecDeque::len)
    }

    pub fn is_empty(&self) -> bool {
        let bufs = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        bufs.values().all(VecDeque::is_empty)
    }

    /// Per-pane level counts for entries matching `filter`.
    pub fn counts(&self, filter: &LogFilter, now: DateTime<Utc>) -> BTreeMap<String, LogCounts> {
        let mut out: BTreeMap<String, LogCounts> = BTreeMap::new();
        for e in self.query(&LogFilter { limit: None, ..filter.clone() }, now) {
            out.entry(e.pane_id).or_default().add(e.level);
        }
        out
    }

    pub fn clear(&self) {
        self.buffers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// `HH:MM:SS.mmm [pane] LEVEL source: message`
pub fn format_entry(e: &LogEntry) -> String {
    format!(
        "{} [{}] {:<5} {}: {}",
        e.timestamp.with_timezone(&chrono::Local).format("%H:%M:%S%.3f"),
        e.pane_id,
        e.level,
        e.source,
        e.message
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
    }

    fn entry(pane: &str, secs: i64, level: LogLevel, msg: &str) -> LogEntry {
        LogEntry { timestamp: at(secs), pane_id: pane.into(), level, source: LogSource::Console, message: msg.into() }
    }

    #[test]
    fn ring_buffer_drops_oldest_per_pane() {
        let m = LogManager::new(3);
        for i in 0..5 {
            m.push(entry("a", i, LogLevel::Info, &format!("a{i}")));
        }
        m.push(entry("b", 0, LogLevel::Info, "b0"));
        assert_eq!(m.len("a"), 3);
        assert_eq!(m.len("b"), 1);
        let msgs: Vec<_> = m
            .query(&LogFilter { panes: vec!["a".into()], ..Default::default() }, at(10))
            .into_iter()
            .map(|e| e.message)
            .collect();
        assert_eq!(msgs, ["a2", "a3", "a4"]);
    }

    #[test]
    fn filters_by_level_pane_source_and_regex() {
        let m = LogManager::new(100);
        m.push(entry("web", 1, LogLevel::Debug, "noise"));
        m.push(entry("web", 2, LogLevel::Error, "TypeError: x is undefined"));
        m.push(entry("ios", 3, LogLevel::Warn, "slow frame"));
        let mut net = entry("ios", 4, LogLevel::Error, "GET /api 500");
        net.source = LogSource::Network;
        m.push(net);

        let f = LogFilter { min_level: Some(LogLevel::Warn), ..Default::default() };
        assert_eq!(m.query(&f, at(10)).len(), 3);

        let f = LogFilter { min_level: Some(LogLevel::Error), panes: vec!["ios".into()], ..Default::default() };
        assert_eq!(m.query(&f, at(10))[0].message, "GET /api 500");

        let f = LogFilter::default().with_pattern(r"(?i)typeerror|5\d\d").unwrap();
        assert_eq!(m.query(&f, at(10)).len(), 2);

        let f = LogFilter { sources: vec![LogSource::Network], ..Default::default() };
        assert_eq!(m.query(&f, at(10)).len(), 1);

        assert!(LogFilter::default().with_pattern("(").is_err());
    }

    #[test]
    fn time_filter_uses_injected_now() {
        let m = LogManager::new(100);
        m.push(entry("web", 0, LogLevel::Info, "old"));
        m.push(entry("web", 95, LogLevel::Info, "recent"));
        m.push(entry("web", 100, LogLevel::Info, "edge"));
        let f = LogFilter { since_secs: Some(10), ..Default::default() };
        let msgs: Vec<_> = m.query(&f, at(100)).into_iter().map(|e| e.message).collect();
        assert_eq!(msgs, ["recent", "edge"]);
        let f = LogFilter { since_secs: Some(u64::MAX), ..Default::default() };
        assert_eq!(m.query(&f, at(100)).len(), 3);
    }

    #[test]
    fn query_merges_by_time_and_limits_to_newest() {
        let m = LogManager::new(100);
        m.push(entry("b", 3, LogLevel::Info, "b3"));
        m.push(entry("a", 1, LogLevel::Info, "a1"));
        m.push(entry("a", 5, LogLevel::Info, "a5"));
        m.push(entry("b", 2, LogLevel::Info, "b2"));
        let all: Vec<_> = m.query(&LogFilter::default(), at(10)).into_iter().map(|e| e.message).collect();
        assert_eq!(all, ["a1", "b2", "b3", "a5"]);
        let f = LogFilter { limit: Some(2), ..Default::default() };
        let last: Vec<_> = m.query(&f, at(10)).into_iter().map(|e| e.message).collect();
        assert_eq!(last, ["b3", "a5"]);
    }

    #[test]
    fn counts_per_pane() {
        let m = LogManager::new(100);
        m.push(entry("a", 1, LogLevel::Error, "e"));
        m.push(entry("a", 2, LogLevel::Error, "e"));
        m.push(entry("b", 3, LogLevel::Warn, "w"));
        let c = m.counts(&LogFilter { limit: Some(1), ..Default::default() }, at(10));
        assert_eq!(c["a"].error, 2);
        assert_eq!(c["b"].warn, 1);
        assert!(!m.is_empty());
        m.clear();
        assert!(m.is_empty());
    }

    #[tokio::test]
    async fn broadcast_delivers_pushed_entries() {
        let m = LogManager::new(10);
        let mut rx = m.subscribe();
        m.push(entry("a", 1, LogLevel::Info, "hello"));
        assert_eq!(rx.recv().await.unwrap().message, "hello");
        assert!(format_entry(&entry("a", 1, LogLevel::Warn, "m")).contains("[a] WARN  console: m"));
    }
}
