//! 通知「已读水位」—— 让顶部红点真的能消掉。
//!
//! ## 为什么需要一份本地水位
//!
//! 抖音的 `/aweme/v1/web/notice/` 支持 `is_mark_read=1`，但**只在第一次拉首页时
//! 生效**，而且 `/aweme/v1/web/notice/count/` 对「没被拉过的通知分组」照样计数，
//! 也不吃已读回执。于是会出现：
//!
//! - 用户看完通知 → 下次启动红点又亮（服务端还记着那些从未拉取的分组）；
//! - 用户只是打开消息浮层、一条都没点 → 我们传 `is_mark_read=1` 就把红点清掉，
//!   等于替用户「已读」了他没看的内容。
//!
//! 我们的取舍：**列表请求永远不传 `is_mark_read=1`**（只读），改成在本地记一条
//! 水位（`seen` / `unread_baseline` / `latest_time` / `latest_id`）。红点显示的是
//! 「基线之后新增的量」，用户真打开面板才抬基线。
//!
//! 这套逻辑与参考项目 `internal/app/notice_seen.go` 一一对应（`markNoticesSeen` /
//! `applyLoadedUnread`），连边界都照抄：上游计数比基线还小说明服务端重置过，
//! 基线跟着下调；计数大于基线只报差值；差值判断不出来时退化为「比水位更新的条数」。
//!
//! ## 落盘
//!
//! `bd_notice_seen_v1.json`，与 `config.json` 同目录，按 `sec_uid` 分账号。
//! 原子写（`*.json.tmp` → rename）。文件读不出来就当空表，绝不让通知功能挂掉。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 落盘文件名：`bd_` 前缀表明这是本应用自己的数据，不是网页版存储。
const FILE_NAME: &str = "bd_notice_seen_v1.json";

type SeenMap = HashMap<String, SeenEntry>;

/// 单测开关：默认在测试构建里**不写盘**。
///
/// `apply` / `mark_seen` 会顺手落盘（真实运行需要），但单测跑在仓库目录里，
/// 不该留下 `bd_notice_seen_v1.json`，更不该因为并发跑测而互相踩。
#[cfg(test)]
static TEST_NO_DISK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// 单个账号的水位。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SeenEntry {
    /// 是否已经「看过」通知面板。没看过就完全不干预上游计数。
    #[serde(default, skip_serializing_if = "is_false")]
    pub seen: bool,
    /// 看面板那一刻上游报的未读数。红点 = 当前计数 - 基线。
    #[serde(default)]
    pub unread_baseline: i64,
    /// 看面板那一刻最新一条通知的时间（秒）。
    #[serde(default)]
    pub latest_time: i64,
    /// 同一秒里最新一条的 id，用来区分「同一秒又来了新的」。
    #[serde(default)]
    pub latest_id: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn file_path() -> PathBuf {
    crate::config::Config::path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
        .join(FILE_NAME)
}

fn store() -> &'static Mutex<Option<SeenMap>> {
    static STORE: OnceLock<Mutex<Option<SeenMap>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(None))
}

fn load() -> SeenMap {
    let path = file_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<SeenMap>(&text).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// 拿内存表跑一段逻辑；`true` 表示改过，落盘。
///
/// 改与写分开是刻意的：`save` 需要 `&map`，如果和 `get_mut` 混在一个表达式里，
/// 借用关系会变得难读（而且本地不能 `cargo` 验证）。这里用布尔量把两段隔开。
fn with_store<R>(f: impl FnOnce(&mut SeenMap) -> (R, bool)) -> R {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(load);
    let (out, dirty) = f(map);
    if dirty {
        let snapshot = map.clone();
        save(&snapshot);
    }
    out
}

/// 原子写：先写 `*.json.tmp` 再 rename。
fn save(map: &SeenMap) {
    // 单测只验算法，不许在 target/ 里留垃圾文件。
    #[cfg(test)]
    if TEST_NO_DISK.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let path = file_path();
    let Ok(text) = serde_json::to_vec_pretty(map) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 一条通知的时间（秒）。缺字段/负数都当 0，避免把水位推成未来。
fn notice_time(item: &Value) -> i64 {
    item.get("create_time")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0)
}

fn notice_id(item: &Value) -> &str {
    item.get("id").and_then(|v| v.as_str()).unwrap_or("")
}

/// 这批通知里最新一条的 `(时间, id)`。
pub fn newest_mark(notices: &[Value]) -> (i64, String) {
    let mut best_time = 0i64;
    let mut best_id = String::new();
    for item in notices {
        let t = notice_time(item);
        let id = notice_id(item);
        if t > best_time || (t == best_time && best_id.is_empty() && !id.is_empty()) {
            best_time = t;
            best_id = id.to_string();
        }
    }
    (best_time, best_id)
}

/// 比水位 `(last_time, last_id)` 严格更新的通知条数。
///
/// 列表是**新的在前**，所以遇到水位那一条就可以停。水位只给了 id 没给时间时，
/// 只数有 id 的条数（没法比较时间）；两者都没有就一条都不算 —— 宁可少报，
/// 也不要拿一个凭空的数字把红点点亮。
pub fn count_newer(notices: &[Value], last_time: i64, last_id: &str) -> i64 {
    let mut count = 0i64;
    for item in notices {
        let t = notice_time(item);
        let id = notice_id(item);
        if !last_id.is_empty() && id == last_id {
            break;
        }
        if last_time > 0 {
            if t < last_time {
                break;
            }
            if t == last_time {
                if !last_id.is_empty() && !id.is_empty() {
                    count += 1;
                    continue;
                }
                break;
            }
            count += 1;
            continue;
        }
        if !last_id.is_empty() && !id.is_empty() {
            count += 1;
        }
    }
    count
}

/// 用户看过通知面板：抬基线到 `raw_unread`，并记住最新一条的水位。
///
/// `raw_unread < 0` 表示「这次不更新基线」（只推进水位）。
pub fn mark_seen(account: &str, raw_unread: i64, notices: &[Value]) {
    let account = account.trim();
    if account.is_empty() {
        return;
    }
    let key = account.to_string();
    let (latest_time, latest_id) = newest_mark(notices);
    with_store(move |map| {
        let entry = map.entry(key).or_default();
        entry.seen = true;
        if raw_unread >= 0 {
            entry.unread_baseline = raw_unread;
        }
        let newer = latest_time > entry.latest_time
            || (latest_time == entry.latest_time
                && !latest_id.is_empty()
                && latest_id != entry.latest_id);
        if newer {
            entry.latest_time = latest_time;
            entry.latest_id = latest_id;
        }
        ((), true)
    });
}

/// 把上游的原始未读数折算成「用户真正还没看过的量」。
///
/// `top_notices` 是当前列表页的最新几条（新的在前），用来在计数判断不出来时
/// 退化成「比水位更新的条数」。
pub fn apply(account: &str, raw_unread: i64, top_notices: &[Value]) -> i64 {
    let account = account.trim();
    if raw_unread <= 0 {
        // 上游已经归零：基线留着只会在下次计数上涨时多减一截，顺手清掉。
        if !account.is_empty() {
            let key = account.to_string();
            with_store(move |map| {
                let mut dirty = false;
                if let Some(entry) = map.get_mut(&key) {
                    if entry.seen && entry.unread_baseline != 0 {
                        entry.unread_baseline = 0;
                        dirty = true;
                    }
                }
                ((), dirty)
            });
        }
        return 0;
    }
    if account.is_empty() {
        return raw_unread;
    }
    let key = account.to_string();
    with_store(move |map| {
        let Some(entry) = map.get(&key).cloned() else {
            return (raw_unread, false);
        };
        if !entry.seen {
            return (raw_unread, false);
        }
        if raw_unread > entry.unread_baseline {
            return (raw_unread - entry.unread_baseline, false);
        }
        let mut dirty = false;
        if raw_unread < entry.unread_baseline {
            // 服务端计数回落（用户在其他端读掉了 / 分组被清），基线跟着下调。
            if let Some(live) = map.get_mut(&key) {
                live.unread_baseline = raw_unread;
                dirty = true;
            }
        }
        if !top_notices.is_empty() && (entry.latest_time > 0 || !entry.latest_id.is_empty()) {
            let newer = count_newer(top_notices, entry.latest_time, &entry.latest_id);
            if newer > 0 {
                return (newer, dirty);
            }
        }
        (0, dirty)
    })
}

/// 读当前水位（诊断 / 设置页用）。
pub fn entry(account: &str) -> Option<SeenEntry> {
    let account = account.trim();
    if account.is_empty() {
        return None;
    }
    let key = account.to_string();
    with_store(move |map| (map.get(&key).cloned(), false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn newest_mark_takes_largest_time_then_id() {
        let list = vec![
            json!({ "id": "b", "create_time": 100 }),
            json!({ "id": "a", "create_time": 100 }),
            json!({ "id": "c", "create_time": 90 }),
        ];
        assert_eq!(newest_mark(&list), (100, "b".into()));
        assert_eq!(newest_mark(&[]), (0, String::new()));
    }

    #[test]
    fn count_newer_stops_at_watermark() {
        let list = vec![
            json!({ "id": "n3", "create_time": 300 }),
            json!({ "id": "n2", "create_time": 200 }),
            json!({ "id": "n1", "create_time": 100 }),
        ];
        assert_eq!(count_newer(&list, 200, "n2"), 1);
        assert_eq!(count_newer(&list, 300, "n3"), 0);
        assert_eq!(count_newer(&list, 0, "n1"), 2);
        // 水位都没有：一条都不算，别凭空点亮红点。
        assert_eq!(count_newer(&list, 0, ""), 0);
    }

    /// 参考 `applyLoadedUnread` 的几条分支。纯函数部分不落盘，这里直接测
    /// `apply` 的行为（内存表由 `entry` / `mark_seen` 驱动）。
    #[test]
    fn apply_prefers_mark_seen_then_adds_only_new() {
        let id = "test-apply-acc";
        let notices = vec![
            json!({ "id": "a", "create_time": 100 }),
            json!({ "id": "b", "create_time": 90 }),
        ];
        mark_seen(id, 5, &notices);
        // 刚看过：0。
        assert_eq!(apply(id, 5, &notices), 0);
        // 计数涨了：只报增量。
        assert_eq!(apply(id, 8, &notices), 3);
        // 计数没涨，但来了更新的两条：退化成条数差。
        let top = vec![
            json!({ "id": "c", "create_time": 120 }),
            json!({ "id": "a", "create_time": 100 }),
            json!({ "id": "b", "create_time": 90 }),
        ];
        assert_eq!(apply(id, 5, &top), 1);
        // 计数回落：基线下调并回 0。
        assert_eq!(apply(id, 3, &[]), 0);
        assert_eq!(entry(id).unwrap().unread_baseline, 3);
        // 上游归零：基线清干净。
        assert_eq!(apply(id, 0, &[]), 0);
        assert_eq!(entry(id).unwrap().unread_baseline, 0);
    }

    #[test]
    fn unknown_account_returns_raw() {
        assert_eq!(apply("never-seen-account", 7, &[]), 7);
    }
}
