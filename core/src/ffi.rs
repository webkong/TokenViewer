use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Datelike, Local, Timelike};

use crate::storage::Database;
use crate::sync;

/// Convert a UTC `hour_start` bucket (`YYYY-MM-DDTHH:MM:SSZ`) to a local date
/// string (`YYYY-MM-DD`), matching SQLite's
/// `strftime('%Y-%m-%d', hour_start, 'localtime')`.
fn local_date(hour_start: &str) -> Option<String> {
    let ts = DateTime::parse_from_rfc3339(hour_start)
        .ok()?
        .with_timezone(&Local);
    Some(format!(
        "{:04}-{:02}-{:02}",
        ts.year(),
        ts.month(),
        ts.day()
    ))
}

/// Like [`local_date`] but with the hour appended (`YYYY-MM-DDTHH`), matching
/// `strftime('%Y-%m-%dT%H', hour_start, 'localtime')`.
fn local_hour(hour_start: &str) -> Option<String> {
    let ts = DateTime::parse_from_rfc3339(hour_start)
        .ok()?
        .with_timezone(&Local);
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}",
        ts.year(),
        ts.month(),
        ts.day(),
        ts.hour()
    ))
}

pub struct CoreHandle {
    pub db: Database,
    pub db_path: PathBuf,
    pub home_dir: PathBuf,
    pub skills: crate::skills::SkillsCore,
    pub device_sync: Mutex<crate::device_sync::DeviceSyncEngine>,
}

/// Initialize the core with a database path. Returns null on failure.
/// home_dir is inferred as db_path's grandparent (e.g. ~/.tokenviewer/data.db → ~).
///
/// # Safety
/// `db_path` must be a valid, non-null, NUL-terminated C string pointer.
#[no_mangle]
pub extern "C" fn tt_init(db_path: *const c_char) -> *mut CoreHandle {
    if db_path.is_null() {
        return std::ptr::null_mut();
    }
    let path_str = match unsafe { CStr::from_ptr(db_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return std::ptr::null_mut(),
    };

    let path = match crate::skills::agent_config::expand_path(path_str) {
        Ok(path) => path,
        Err(_) => return std::ptr::null_mut(),
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return std::ptr::null_mut();
        }
    }

    let home_dir = path
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".to_string()))
        });

    match Database::open(&path) {
        Ok(db) => {
            let config_dir = match migrate_skills_manager_config(&home_dir) {
                Ok(path) => path,
                Err(_) => return std::ptr::null_mut(),
            };
            let persisted_config = load_skills_config(&config_dir);
            let env_source_root = std::env::var("TOKENVIEWER_SKILLS_ROOT").ok();
            let persisted_source_root_raw = persisted_config
                .as_ref()
                .and_then(|c| c.source_root_raw.clone());
            // Default global skills library root. Deliberately NOT `~/.agents/skills`:
            // that path collides with a convention some agents (e.g. Codex) scan on
            // their own, so a skill organized there can become visible to an agent
            // without the user ever creating a symlink — defeating the whole point of
            // per-agent symlink-based visibility control. `~/.tokenviewer/...` isn't
            // scanned by any known agent, so only explicit symlinks grant visibility.
            // Existing users with a persisted/custom path (below) are unaffected.
            let default_source_root = "~/.tokenviewer/skills".to_string();
            let source_root_display = env_source_root
                .clone()
                .or(persisted_source_root_raw.clone())
                .or_else(|| {
                    persisted_config
                        .as_ref()
                        .and_then(|c| c.source_root.as_ref())
                        .map(|path| display_path(path, &home_dir))
                })
                .unwrap_or(default_source_root.clone());
            let source_root_raw = env_source_root
                .as_deref()
                .or(persisted_source_root_raw.as_deref())
                .or_else(|| {
                    persisted_config
                        .as_ref()
                        .and_then(|c| c.source_root.as_ref())
                        .and_then(|path| path.to_str())
                });
            let source_root = match source_root_raw {
                Some(raw) => match crate::path_policy::absolute_path(raw, &home_dir) {
                    Ok(path) => path,
                    Err(_) => return std::ptr::null_mut(),
                },
                None => home_dir.join(".tokenviewer").join("skills"),
            };

            let mut skills = match crate::skills::SkillsCore::new(&db, source_root, config_dir) {
                Ok(skills) => skills,
                Err(_) => return std::ptr::null_mut(),
            };
            skills.source_root_display = source_root_display;
            if let Some(config) = persisted_config {
                skills.git_remote_url = config.git_remote_url;
                skills.git_platform = config.git_platform;
                skills.git_branch = config
                    .git_branch
                    .filter(|branch| !branch.trim().is_empty())
                    .unwrap_or_else(|| "main".to_string());
                skills.git_user_name = config.git_user_name;
                skills.git_user_email = config.git_user_email;
            }
            if let Some(git) = skills.git.as_ref() {
                let _ = git.set_sync_branch(&skills.git_branch);
            }

            let device_sync = match crate::device_sync::DeviceSyncEngine::new_with_db(
                home_dir.clone(),
                skills.source_root.clone(),
                path.clone(),
            ) {
                Ok(engine) => engine,
                Err(_) => return std::ptr::null_mut(),
            };

            Box::into_raw(Box::new(CoreHandle {
                db,
                db_path: path,
                home_dir,
                skills,
                device_sync: Mutex::new(device_sync),
            }))
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Owned by the scan queue. Never aliases the mutable Skills or Device Sync state.
pub struct ScanHandle {
    db: Database,
    home_dir: PathBuf,
}

/// # Safety
/// Called once during initialization with a live, exclusively accessed core.
#[no_mangle]
pub unsafe extern "C" fn tt_scan_open(handle: *const CoreHandle) -> *mut ScanHandle {
    let Some(core) = (unsafe { handle.as_ref() }) else {
        return std::ptr::null_mut();
    };
    let Ok(db) = Database::open_scanner(&core.db_path) else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(ScanHandle {
        db,
        home_dir: core.home_dir.clone(),
    }))
}

/// # Safety
/// The caller must serialize all uses of the handle returned by tt_scan_open.
#[no_mangle]
pub unsafe extern "C" fn tt_scan_usage(handle: *mut ScanHandle, rebuild: i32) -> *mut c_char {
    let Some(scan) = (unsafe { handle.as_ref() }) else {
        return std::ptr::null_mut();
    };
    run_usage_scan(&scan.db, &scan.home_dir, rebuild != 0)
}

/// # Safety
/// Same as tt_scan_usage.
#[no_mangle]
pub unsafe extern "C" fn tt_scan_sessions(handle: *mut ScanHandle) -> *mut c_char {
    let Some(scan) = (unsafe { handle.as_ref() }) else {
        return std::ptr::null_mut();
    };
    run_session_scan(&scan.db, &scan.home_dir)
}

/// # Safety
/// Release the scanner exactly once after draining all outstanding scans.
#[no_mangle]
pub unsafe extern "C" fn tt_scan_close(handle: *mut ScanHandle) {
    if !handle.is_null() {
        unsafe { drop(Box::from_raw(handle)) };
    }
}

/// Sync all agents. `providers_synced` remains as a compatibility alias.
///
/// # Safety
/// `handle` must be a valid pointer returned by `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_sync_all(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    run_usage_scan(&handle.db, &handle.home_dir, false)
}

fn run_usage_scan(db: &Database, home: &Path, rebuild: bool) -> *mut c_char {
    let result = if rebuild {
        sync::rebuild_all(db, home)
    } else {
        sync::sync_all(db, home)
    };
    let json = serde_json::json!({
        "agents_synced": result.agents_synced,
        "providers_synced": result.agents_synced,
        "records_added": result.records_added,
        "errors": result.errors,
    });
    to_json_cstring(&json)
}

/// Discover Codex homes used by the default CLI and isolated host apps.
/// `force` triggers the bounded filesystem scan instead of using its daily cache.
///
/// # Safety
/// `handle` must be a valid pointer returned by `tt_init`, or null.
#[no_mangle]
pub extern "C" fn tt_get_codex_homes(handle: *mut CoreHandle, force: i32) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(handle) => handle,
        None => return std::ptr::null_mut(),
    };
    let homes = crate::codex_home::discover_with_database(&handle.db, &handle.home_dir, force != 0);
    to_json_cstring(&homes)
}

/// Replace user-configured extra Codex homes. Takes a JSON string array and
/// returns `{ "ok": true, "homes": [...] }` on success.
///
/// # Safety
/// `handle` and `json` must be valid pointers.
#[no_mangle]
pub extern "C" fn tt_set_codex_additional_homes(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(handle) => handle,
        None => return to_json_cstring(&serde_json::json!({"ok": false, "error": "Null handle"})),
    };
    if json.is_null() {
        return to_json_cstring(&serde_json::json!({"ok": false, "error": "Null json"}));
    }
    let paths: Vec<String> = match unsafe { from_cstring_json(json) } {
        Ok(paths) => paths,
        Err(error) => return to_json_cstring(&serde_json::json!({"ok": false, "error": error})),
    };
    match crate::codex_home::set_additional_homes(&handle.db, &handle.home_dir, &paths) {
        Ok(homes) => to_json_cstring(&serde_json::json!({"ok": true, "homes": homes})),
        Err(error) => to_json_cstring(&serde_json::json!({"ok": false, "error": error})),
    }
}

/// Replace the runtime LiteLLM pricing table from a JSON object of model
/// entries (per-token USD cost fields, as in LiteLLM's model_prices_and_context_window.json).
/// Returns `{ "ok": true, "models": <count> }` on success, or
/// `{ "ok": false, "error": ... }` when the JSON is invalid.
///
/// # Safety
/// `json` must be a valid, non-null, NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_set_pricing(json: *const c_char) -> *mut c_char {
    if json.is_null() {
        return to_json_cstring(&serde_json::json!({"ok": false, "error": "Null json"}));
    }
    let raw = match unsafe { CStr::from_ptr(json) }.to_str() {
        Ok(s) => s,
        Err(e) => {
            return to_json_cstring(&serde_json::json!({"ok": false, "error": e.to_string()}))
        }
    };
    match crate::pricing::set_pricing_override(raw) {
        Ok(models) => to_json_cstring(&serde_json::json!({"ok": true, "models": models})),
        Err(error) => to_json_cstring(&serde_json::json!({"ok": false, "error": error})),
    }
}

/// Reparse raw sources, then atomically replace processed data on success.
/// Returns the same JSON shape as `tt_sync_all`.
///
/// # Safety
/// `handle` must be a valid pointer returned by `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_rebuild_all(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };

    run_usage_scan(&handle.db, &handle.home_dir, true)
}

/// Get agent status. Returns JSON array of agent info.
///
/// # Safety
/// `handle` must be a valid pointer returned by `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_get_agent_status(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    let sources = crate::parsers::all_parser_sources();

    let statuses: Vec<serde_json::Value> = sources
        .iter()
        .map(|&source| {
            let cursor = handle.db.get_cursor(source).ok().flatten();
            let last_sync = cursor.as_ref().map(|c| c.updated_at.clone());
            let record_count = handle.db.count_records_by_source(source).unwrap_or(0);
            serde_json::json!({
                "source": source,
                "installed": last_sync.is_some() || record_count > 0,
                "last_sync": last_sync,
                "record_count": record_count,
            })
        })
        .collect();

    to_json_cstring(&statuses)
}

/// Compatibility alias for clients built before agent terminology was adopted.
#[no_mangle]
pub extern "C" fn tt_get_provider_status(handle: *mut CoreHandle) -> *mut c_char {
    tt_get_agent_status(handle)
}

/// Read requests never borrow the writer handle. Each call owns its WAL snapshot.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ReadRequest {
    Dashboard {
        from: String,
        to: String,
        hourly: bool,
        source: String,
        history: Option<[String; 2]>,
    },
    Sessions {
        source: String,
        offset: i32,
        limit: i32,
    },
    SessionCount {
        source: String,
    },
    SessionSources,
    HistoryDetails,
}

fn read_snapshot(db: &Database, request: ReadRequest) -> rusqlite::Result<*mut c_char> {
    let _snapshot = db.conn().unchecked_transaction()?;
    Ok(match request {
        ReadRequest::Sessions {
            source,
            offset,
            limit,
        } => to_json_cstring(&db.list_sessions(Some(&source), offset.into(), limit.into())?),
        ReadRequest::SessionCount { source } => {
            let count = db.count_sessions(Some(&source))?;
            to_json_cstring(&serde_json::json!({ "count": count }))
        }
        ReadRequest::HistoryDetails => {
            let projects = db.query_project_usage()?;
            let heatmap = db.query_heatmap(53)?;
            to_json_cstring(&serde_json::json!({ "projects": projects, "heatmap": heatmap }))
        }
        ReadRequest::SessionSources => to_json_cstring(&db.list_session_sources()?),
        ReadRequest::Dashboard {
            from,
            to,
            hourly,
            source,
            history,
        } => {
            let mut summary = db.query_summary(&from, &to)?;
            let mut models = db.query_model_breakdown(&from, &to)?;
            let mut trend = if hourly {
                db.query_hourly_for_source(&from, &to, &source)?
            } else {
                db.query_daily_for_source(&from, &to, &source)?
            };
            let mut daily = history
                .as_ref()
                .map(|[start, end]| db.query_daily(start, end))
                .transpose()?;
            let mut by_model = HashMap::new();
            let mut by_period = HashMap::new();
            let mut by_day = HashMap::new();
            let (start, end) = history
                .as_ref()
                .map(|[a, b]| (a.min(&from), b.max(&to)))
                .unwrap_or((&from, &to));
            // Price each half-hour bucket once, even when the selected range
            // overlaps the all-time cards and daily details.
            for row in db.bucket_records(start, end)? {
                let cost = crate::pricing::compute_row_cost(&row);
                if let Some([a, b]) = &history {
                    if a <= &row.hour_start && &row.hour_start < b {
                        if let Some(day) = local_date(&row.hour_start) {
                            *by_day.entry(day).or_insert(0.0) += cost;
                        }
                    }
                }
                if row.hour_start < from || row.hour_start >= to {
                    continue;
                }
                summary.total_cost_usd += cost;
                if source.is_empty() || row.source == source {
                    let key = if hourly {
                        local_hour(&row.hour_start)
                    } else {
                        local_date(&row.hour_start)
                    };
                    if let Some(key) = key {
                        *by_period.entry(key).or_insert(0.0) += cost;
                    }
                }
                *by_model.entry((row.source, row.model)).or_insert(0.0) += cost;
            }
            for model in &mut models {
                model.total_cost_usd = by_model
                    .remove(&(model.source.clone(), model.model.clone()))
                    .unwrap_or_default();
            }
            for point in &mut trend {
                point.total_cost_usd = by_period.remove(&point.date).unwrap_or_default();
            }
            for point in daily.iter_mut().flatten() {
                point.total_cost_usd = by_day.remove(&point.date).unwrap_or_default();
            }
            to_json_cstring(&serde_json::json!({
                "summary": summary, "models": models, "trend": trend, "daily": daily,
            }))
        }
    })
}

/// # Safety
/// Both pointers must be valid NUL-terminated UTF-8 strings or null.
#[no_mangle]
pub unsafe extern "C" fn tt_read_snapshot(path: *const c_char, json: *const c_char) -> *mut c_char {
    if path.is_null() || json.is_null() {
        return std::ptr::null_mut();
    }
    let result = (|| {
        let path = Path::new(unsafe { CStr::from_ptr(path) }.to_str().ok()?);
        let request = serde_json::from_slice(unsafe { CStr::from_ptr(json) }.to_bytes()).ok()?;
        let db = Database::open_read_only(path).ok()?;
        read_snapshot(&db, request).ok()
    })();
    result.unwrap_or(std::ptr::null_mut())
}

/// Query usage summary for a date range. Returns JSON string (caller must free with tt_free_string).
///
/// # Safety
/// `handle` must be valid (from `tt_init`); `from`/`to` must be valid NUL-terminated C strings.
/// Returns null if any pointer is null or the query fails.
#[no_mangle]
pub extern "C" fn tt_query_summary(
    handle: *mut CoreHandle,
    from: *const c_char,
    to: *const c_char,
) -> *mut c_char {
    let (handle, from, to) = match unsafe { unpack_query_args(handle, from, to) } {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };
    match handle.db.query_summary(&from, &to) {
        Ok(mut summary) => {
            // Compute total cost from 30-min buckets so peak/off-peak pricing
            // keys off the actual usage hour.
            if let Ok(rows) = handle.db.bucket_records(&from, &to) {
                summary.total_cost_usd = rows.iter().map(crate::pricing::compute_row_cost).sum();
            }
            to_json_cstring(&summary)
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Query daily usage. Returns JSON string.
///
/// # Safety
/// See `tt_query_summary`.
#[no_mangle]
pub extern "C" fn tt_query_daily(
    handle: *mut CoreHandle,
    from: *const c_char,
    to: *const c_char,
) -> *mut c_char {
    let (handle, from, to) = match unsafe { unpack_query_args(handle, from, to) } {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };
    match handle.db.query_daily(&from, &to) {
        Ok(mut data) => {
            // Compute per-day cost from 30-min buckets, bucketed to local dates.
            if let Ok(rows) = handle.db.bucket_records(&from, &to) {
                let mut cost_by_date: HashMap<String, f64> = HashMap::new();
                for r in &rows {
                    if let Some(date) = local_date(&r.hour_start) {
                        *cost_by_date.entry(date).or_insert(0.0) +=
                            crate::pricing::compute_row_cost(r);
                    }
                }
                for d in &mut data {
                    d.total_cost_usd = cost_by_date.get(&d.date).copied().unwrap_or(0.0);
                }
            }
            to_json_cstring(&data)
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Query hourly breakdown for a single day. Returns JSON string.
///
/// # Safety
/// See `tt_query_summary`.
#[no_mangle]
pub extern "C" fn tt_query_hourly(
    handle: *mut CoreHandle,
    from: *const c_char,
    to: *const c_char,
) -> *mut c_char {
    let (handle, from, to) = match unsafe { unpack_query_args(handle, from, to) } {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };
    match handle.db.query_hourly(&from, &to) {
        Ok(mut data) => {
            if let Ok(rows) = handle.db.bucket_records(&from, &to) {
                let mut cost_by_hour: HashMap<String, f64> = HashMap::new();
                for r in &rows {
                    if let Some(hour) = local_hour(&r.hour_start) {
                        *cost_by_hour.entry(hour).or_insert(0.0) +=
                            crate::pricing::compute_row_cost(r);
                    }
                }
                for d in &mut data {
                    d.total_cost_usd = cost_by_hour.get(&d.date).copied().unwrap_or(0.0);
                }
            }
            to_json_cstring(&data)
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Query daily/hourly trend data for one Agent source.
///
/// # Safety
/// All pointers must be valid C strings; `handle` may be null.
#[no_mangle]
pub extern "C" fn tt_query_agent_trend(
    handle: *mut CoreHandle,
    from: *const c_char,
    to: *const c_char,
    source: *const c_char,
    hourly: i32,
) -> *mut c_char {
    let (handle, from, to) = match unsafe { unpack_query_args(handle, from, to) } {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };
    if source.is_null() {
        return std::ptr::null_mut();
    }
    let source = match unsafe { CStr::from_ptr(source) }.to_str() {
        Ok(value) => value,
        Err(_) => return std::ptr::null_mut(),
    };
    let result = if hourly != 0 {
        handle.db.query_hourly_for_source(&from, &to, source)
    } else {
        handle.db.query_daily_for_source(&from, &to, source)
    };
    match result {
        Ok(mut data) => {
            if let Ok(rows) = handle.db.bucket_records(&from, &to) {
                let mut costs: HashMap<String, f64> = HashMap::new();
                for row in rows.iter().filter(|row| row.source == source) {
                    let key = if hourly != 0 {
                        local_hour(&row.hour_start)
                    } else {
                        local_date(&row.hour_start)
                    };
                    if let Some(key) = key {
                        *costs.entry(key).or_insert(0.0) += crate::pricing::compute_row_cost(row);
                    }
                }
                for point in &mut data {
                    point.total_cost_usd = costs.get(&point.date).copied().unwrap_or(0.0);
                }
            }
            to_json_cstring(&data)
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Query model breakdown. Returns JSON string.
///
/// # Safety
/// See `tt_query_summary`.
#[no_mangle]
pub extern "C" fn tt_query_model_breakdown(
    handle: *mut CoreHandle,
    from: *const c_char,
    to: *const c_char,
) -> *mut c_char {
    let (handle, from, to) = match unsafe { unpack_query_args(handle, from, to) } {
        Some(v) => v,
        None => return std::ptr::null_mut(),
    };
    match handle.db.aggregate_by_model(&from, &to) {
        Ok(rows) => {
            // Cost is peak/off-peak aware, so compute it at the 30-min bucket
            // level and aggregate by (source, model).
            let mut cost_by_model: HashMap<(String, String), f64> = HashMap::new();
            if let Ok(buckets) = handle.db.bucket_records(&from, &to) {
                for b in &buckets {
                    *cost_by_model
                        .entry((b.source.clone(), b.model.clone()))
                        .or_insert(0.0) += crate::pricing::compute_row_cost(b);
                }
            }
            let grand_total: u64 = rows.iter().map(|r| r.total_tokens).sum();
            let entries: Vec<crate::models::ModelBreakdownEntry> = rows
                .iter()
                .map(|r| crate::models::ModelBreakdownEntry {
                    model: r.model.clone(),
                    source: r.source.clone(),
                    total_tokens: r.total_tokens,
                    input_tokens: r.input_tokens,
                    output_tokens: r.output_tokens,
                    cache_tokens: r.cached_input_tokens + r.cache_creation_input_tokens,
                    total_cost_usd: cost_by_model
                        .get(&(r.source.clone(), r.model.clone()))
                        .copied()
                        .unwrap_or(0.0),
                    percentage: if grand_total > 0 {
                        r.total_tokens as f64 / grand_total as f64 * 100.0
                    } else {
                        0.0
                    },
                })
                .collect();
            to_json_cstring(&entries)
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Query all-time project usage. Project details intentionally ignore the
/// dashboard's selected date range, matching the all-days daily details view.
#[no_mangle]
pub extern "C" fn tt_query_project_usage(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(handle) => handle,
        None => return std::ptr::null_mut(),
    };
    match handle.db.query_project_usage() {
        Ok(entries) => to_json_cstring(&entries),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Query heatmap data. Returns JSON string.
///
/// # Safety
/// `handle` must be valid (from `tt_init`), or null (returns null).
#[no_mangle]
pub extern "C" fn tt_query_heatmap(handle: *mut CoreHandle, weeks: i32) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    match handle.db.query_heatmap(weeks.max(1)) {
        Ok(data) => to_json_cstring(&data),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Free a string returned by any tt_* function.
///
/// # Safety
/// `ptr` must be a pointer previously returned by a tt_* function, or null.
#[no_mangle]
pub extern "C" fn tt_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe { drop(CString::from_raw(ptr)) };
    }
}

/// Cursor-specific narrow read-only helper: reads the Cursor account access token
/// from a VS Code `state.vscdb` SQLite database. Fixed schema and a fixed query
/// (no arbitrary SQL, no other keys). Returns a NUL-terminated string that the
/// caller frees with `tt_free_string`, or null on any error.
///
/// # Safety
/// `db_path` must be a valid, non-null, NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_cursor_access_token(db_path: *const c_char) -> *mut c_char {
    if db_path.is_null() {
        return std::ptr::null_mut();
    }
    let path = match unsafe { CStr::from_ptr(db_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return std::ptr::null_mut(),
    };
    match read_cursor_access_token(path) {
        Some(token) => CString::new(token)
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

/// Kiro-specific narrow read-only helper: reports whether the Kiro CLI database
/// contains a non-empty login token. Device registration alone is not a login.
/// This lets UI clients avoid launching `kiro-cli /usage`, which may otherwise
/// attempt a network request even after the user has logged out.
///
/// # Safety
/// `db_path` must be a valid, non-null, NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_kiro_has_login(db_path: *const c_char) -> i32 {
    if db_path.is_null() {
        return 0;
    }
    let path = match unsafe { CStr::from_ptr(db_path) }.to_str() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    if kiro_has_login(path) {
        1
    } else {
        0
    }
}

fn kiro_has_login(db_path: &str) -> bool {
    let conn = match rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => conn,
        Err(_) => return false,
    };
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM auth_kv WHERE key = 'kirocli:odic:token' AND trim(value) <> '')",
        [],
        |row| row.get::<_, i32>(0),
    )
    .map(|exists| exists != 0)
    .unwrap_or(false)
}

fn read_cursor_access_token(db_path: &str) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.query_row(
        "SELECT value FROM ItemTable WHERE key = 'cursorAuth/accessToken' LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// Destroy the core handle.
///
/// # Safety
/// `handle` must be a pointer returned by `tt_init`, or null. Must not be used afterward.
#[no_mangle]
pub extern "C" fn tt_destroy(handle: *mut CoreHandle) {
    if !handle.is_null() {
        unsafe { drop(Box::from_raw(handle)) };
    }
}

// --- Skills FFI ---

/// List all scanned skills. Returns JSON array.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_list(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    match scan_skills_for_agents(handle, &[]) {
        Ok(skills) => to_json_cstring(&skills),
        Err(e) => to_json_cstring(&serde_json::json!({ "error": e.to_string() })),
    }
}

/// List scanned skills from source root plus selected agent skill directories.
/// Takes JSON: {"agent_ids": ["claude", "codex", ...]}.
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_list_for_agents(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    if json.is_null() {
        return to_json_cstring(&serde_json::json!({ "error": "Null json" }));
    }

    #[derive(serde::Deserialize)]
    struct ListSkillsReq {
        #[serde(default)]
        agent_ids: Vec<String>,
    }

    let s = match unsafe { CStr::from_ptr(json) }.to_str() {
        Ok(s) => s,
        Err(e) => return to_json_cstring(&serde_json::json!({ "error": e.to_string() })),
    };
    let req: ListSkillsReq = match serde_json::from_str(s) {
        Ok(req) => req,
        Err(e) => return to_json_cstring(&serde_json::json!({ "error": e.to_string() })),
    };

    match scan_skills_for_agents(handle, &req.agent_ids) {
        Ok(skills) => to_json_cstring(&skills),
        Err(e) => to_json_cstring(&serde_json::json!({ "error": e.to_string() })),
    }
}

fn scan_skills_for_agents(
    handle: &CoreHandle,
    agent_ids: &[String],
) -> Result<Vec<crate::skills::models::SkillEntry>, String> {
    let mut by_id: HashMap<String, crate::skills::models::SkillEntry> = HashMap::new();

    // Track skill IDs discovered directly in source_root. Those are global
    // skills — their compatible_agents=["*"] must NOT be narrowed just because
    // an agent dir holds a symlink pointing back at them after organize.
    let mut source_root_ids: HashSet<String> = HashSet::new();
    for skill in handle.skills.scanner.scan_all()? {
        source_root_ids.insert(skill.id.clone());
        by_id.insert(skill.id.clone(), skill);
    }

    for agent_id in agent_ids {
        let Some(agent) = handle.skills.registry.find(agent_id) else {
            continue;
        };
        let path = match crate::skills::agent_config::expand_path(&agent.skills_path) {
            Ok(path) => path,
            Err(_) => continue,
        };
        if let Ok(skills) = handle.skills.scanner.scan_path(&path) {
            for mut skill in skills {
                if is_agent_built_in_skill(agent_id, &path, Path::new(&skill.source_dir)) {
                    skill.is_built_in = true;
                }
                if !skill.agent_ids.contains(agent_id) {
                    skill.agent_ids.push(agent_id.clone());
                }

                // Source-aware compatible_agents: when the skill has no
                // user-authored manifest, rewrite the default wildcard to the
                // concrete agent(s) whose on-disk dirs contain it. This lets the
                // UI distinguish built-in/agent-scoped skills from generic ones
                // without hardcoding any specific agent.
                //
                // Skip this merge for skills already registered in source_root:
                // they are global/universal, and re-discovering them through an
                // agent's post-organize symlink must not narrow ["*"].
                if !source_root_ids.contains(&skill.id) {
                    skill.manifest.merge_compatible_agent(agent_id);
                }

                let agent_id = agent_id.clone();
                let is_global = source_root_ids.contains(&skill.id);
                let is_built_in = skill.is_built_in;
                by_id
                    .entry(skill.id.clone())
                    .and_modify(|existing| {
                        if !existing.agent_ids.contains(&agent_id) {
                            existing.agent_ids.push(agent_id.clone());
                        }
                        existing.is_built_in |= is_built_in;
                        if !is_global {
                            existing.manifest.merge_compatible_agent(&agent_id);
                        }
                    })
                    .or_insert(skill);
            }
        }
    }

    let mut skills: Vec<_> = by_id.into_values().collect();
    skills.sort_by(|a, b| {
        a.manifest
            .name
            .to_lowercase()
            .cmp(&b.manifest.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(skills)
}

fn is_agent_built_in_skill(agent_id: &str, skills_path: &Path, skill_path: &Path) -> bool {
    if agent_id != "codex" {
        return false;
    }

    let system_dir = skills_path.join(".system");
    if !system_dir.join(".codex-system-skills.marker").is_file() {
        return false;
    }

    if skill_path
        .parent()
        .is_some_and(|parent| parent == system_dir)
    {
        return true;
    }

    let Some(skill_name) = skill_path.file_name() else {
        return false;
    };
    system_dir.join(skill_name).symlink_metadata().is_ok()
}

#[cfg(test)]
mod skills_scan_tests {
    use super::is_agent_built_in_skill;
    use std::fs;

    #[test]
    fn codex_system_marker_marks_built_in_skill() {
        let dir = tempfile::TempDir::new().unwrap();
        let skills_path = dir.path().join(".codex").join("skills");
        let system_dir = skills_path.join(".system");
        let skill_dir = system_dir.join("imagegen");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(system_dir.join(".codex-system-skills.marker"), "codex").unwrap();

        assert!(is_agent_built_in_skill("codex", &skills_path, &skill_dir));
    }

    #[test]
    fn ordinary_agent_skill_is_not_built_in() {
        let dir = tempfile::TempDir::new().unwrap();
        let codex_skills = dir.path().join(".codex").join("skills");
        let codex_skill = codex_skills.join("imagegen");
        fs::create_dir_all(&codex_skill).unwrap();

        let claude_skills = dir.path().join(".claude").join("skills");
        let claude_skill = claude_skills.join("test-driven-development");
        fs::create_dir_all(&claude_skill).unwrap();

        assert!(!is_agent_built_in_skill(
            "codex",
            &codex_skills,
            &codex_skill
        ));
        assert!(!is_agent_built_in_skill(
            "claude",
            &claude_skills,
            &claude_skill
        ));
    }

    #[test]
    fn codex_system_entry_marks_duplicate_plain_skill_built_in() {
        let dir = tempfile::TempDir::new().unwrap();
        let skills_path = dir.path().join(".codex").join("skills");
        let system_dir = skills_path.join(".system");
        let skill_dir = skills_path.join("imagegen");
        fs::create_dir_all(&system_dir).unwrap();
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(system_dir.join(".codex-system-skills.marker"), "codex").unwrap();

        fs::create_dir_all(system_dir.join("imagegen")).unwrap();

        assert!(is_agent_built_in_skill("codex", &skills_path, &skill_dir));
    }
}

/// Startup metadata only. Installation checks run off the UI thread.
#[no_mangle]
pub extern "C" fn tt_agent_metadata(handle: *mut CoreHandle) -> *mut c_char {
    match unsafe { handle.as_ref() } {
        Some(h) => to_json_cstring(&h.skills.registry.all()),
        None => std::ptr::null_mut(),
    }
}

/// List all registered agents (builtin + custom). Returns JSON array.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_list_agents(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    let mut agents = handle.skills.registry.all();
    let install_status: std::collections::HashMap<String, bool> =
        crate::skills::agent_config::detect_installed_agents_cached(
            &handle.skills.config_dir,
            &agents,
            false,
        )
        .into_iter()
        .collect();
    for agent in &mut agents {
        agent.is_installed = install_status.get(&agent.source).copied().unwrap_or(false);
    }
    agents.sort_by(|a, b| {
        b.is_installed
            .cmp(&a.is_installed)
            .then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
            .then_with(|| a.source.cmp(&b.source))
    });
    to_json_cstring(&agents)
}

/// Get git status of the skill source root. Returns JSON object.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_git_status(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    match &handle.skills.git {
        Some(git) => match git.get_status() {
            Ok(status) => to_json_cstring(&status),
            Err(e) => to_json_cstring(&serde_json::json!({ "error": e.to_string() })),
        },
        None => to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git repository",
        )),
    }
}

/// Prepare, resume, resolve or apply a persistent Skills synchronization task.
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_git_sync(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let response = (|| -> Result<serde_json::Value, String> {
        let handle = unsafe { handle.as_mut() }.ok_or("Null handle")?;
        if json.is_null() {
            return Err("Null json".into());
        }
        let request: crate::skills::git_engine::SyncRequest = unsafe { from_cstring_json(json) }?;
        let skills = &mut handle.skills;
        let token = skills.git_token.clone();
        let name = skills.git_user_name.clone();
        let email = skills.git_user_email.clone();
        skills.git.as_mut().ok_or("No git repository")?.sync_task(
            request,
            token.as_deref(),
            name.as_deref(),
            email.as_deref(),
        )
    })();
    match response {
        Ok(value) => to_json_cstring(&value),
        Err(error) => to_json_cstring(&serde_json::json!({"ok":false,"error":error})),
    }
}

/// Organize a skill. Takes JSON: {"skill_id": "...", "agent_id": "..." (optional)}.
/// Returns JSON: {"ok": true/false, "error": "..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_organize(handle: *mut CoreHandle, json: *const c_char) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Null handle",
            ))
        }
    };

    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
            "Null json",
        ));
    }

    #[derive(serde::Deserialize)]
    struct SkillOperationReq {
        skill_id: String,
        agent_id: Option<String>,
    }

    let req: SkillOperationReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    };

    // Use provided agent_id, or default to first agent in registry
    let agent_id = req.agent_id.unwrap_or_else(|| {
        handle
            .skills
            .registry
            .all()
            .first()
            .map(|a| a.source.clone())
            .unwrap_or_default()
    });

    match handle.skills.organize_skill(&req.skill_id, &agent_id) {
        Ok(()) => to_json_cstring(&crate::skills::models::SkillCommandResult::ok()),
        Err(e) => to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    }
}

/// Delete a skill directory from source_root. Takes JSON: {"skill_id": "..."}. Returns JSON: {"ok": true/false, "error": "..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_delete(handle: *mut CoreHandle, json: *const c_char) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Null handle",
            ))
        }
    };

    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
            "Null json",
        ));
    }

    #[derive(serde::Deserialize)]
    struct SkillIdReq {
        skill_id: String,
    }

    let req: SkillIdReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    };

    match handle.skills.delete_skill(&req.skill_id) {
        Ok(()) => to_json_cstring(&crate::skills::models::SkillCommandResult::ok()),
        Err(e) => to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    }
}

/// Install skills into source_root. Takes JSON:
/// {"source_type":"folder|zip|git","path":"...","git_url":"...","replace_existing":false,"selected_skill_ids":[]}
/// Returns SkillInstallResponse: {"ok":true,"status":"selection_required|installed",...}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_install(handle: *mut CoreHandle, json: *const c_char) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillInstallResponse::error(
                "Null handle",
            ))
        }
    };

    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillInstallResponse::error(
            "Null json",
        ));
    }

    let req: crate::skills::models::SkillInstallRequest = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => {
            return to_json_cstring(&crate::skills::models::SkillInstallResponse::error(e));
        }
    };

    match handle.skills.install_skills(req) {
        Ok(response) => to_json_cstring(&response),
        Err(e) => to_json_cstring(&crate::skills::models::SkillInstallResponse::error(e)),
    }
}

/// Restore a skill back to its original agent location. Takes JSON: {"skill_id": "...", "agent_id": "..." (optional)}.
/// Returns JSON: {"ok": true/false, "error": "..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_restore(handle: *mut CoreHandle, json: *const c_char) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Null handle",
            ))
        }
    };

    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
            "Null json",
        ));
    }

    #[derive(serde::Deserialize)]
    struct SkillOperationReq {
        skill_id: String,
        agent_id: Option<String>,
    }

    let req: SkillOperationReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    };

    let agent_id = req.agent_id.unwrap_or_else(|| {
        handle
            .skills
            .registry
            .all()
            .first()
            .map(|a| a.source.clone())
            .unwrap_or_default()
    });

    match handle.skills.restore_skill(&req.skill_id, &agent_id) {
        Ok(()) => to_json_cstring(&crate::skills::models::SkillCommandResult::ok()),
        Err(e) => to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    }
}

/// Link a skill to an agent (create symlink). Takes JSON: {"skill_id": "...", "agent_id": "..."}
/// Returns SkillCommandResult: {"ok":true/false, "error":"..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_link(handle: *mut CoreHandle, json: *const c_char) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Null handle",
            ))
        }
    };
    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
            "Null json",
        ));
    }

    #[derive(serde::Deserialize)]
    struct LinkReq {
        skill_id: String,
        agent_id: String,
    }

    let req: LinkReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    };

    let agent = match handle.skills.registry.find(&req.agent_id) {
        Some(a) => a,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(format!(
                "Agent not found: {}",
                req.agent_id
            )))
        }
    };
    match handle
        .skills
        .symlink
        .create_skill_link(&agent, &req.skill_id)
    {
        Ok(()) => {
            let _ = handle
                .skills
                .registry
                .link_skill(&req.agent_id, &req.skill_id);
            to_json_cstring(&crate::skills::models::SkillCommandResult::ok())
        }
        Err(e) => to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    }
}

/// Unlink a skill from an agent (remove symlink). Takes JSON: {"skill_id": "...", "agent_id": "..."}
/// Returns SkillCommandResult: {"ok":true/false, "error":"..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_unlink(handle: *mut CoreHandle, json: *const c_char) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Null handle",
            ))
        }
    };
    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
            "Null json",
        ));
    }

    #[derive(serde::Deserialize)]
    struct LinkReq {
        skill_id: String,
        agent_id: String,
    }

    let req: LinkReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    };

    let agent = match handle.skills.registry.find(&req.agent_id) {
        Some(a) => a,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(format!(
                "Agent not found: {}",
                req.agent_id
            )))
        }
    };
    match handle
        .skills
        .symlink
        .remove_skill_link(&agent, &req.skill_id)
    {
        Ok(()) => {
            let _ = handle
                .skills
                .registry
                .unlink_skill(&req.agent_id, &req.skill_id);
            to_json_cstring(&crate::skills::models::SkillCommandResult::ok())
        }
        Err(e) => to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    }
}

/// Set an agent skills override. Takes JSON: {"source":"...", "skills_path":"..." (optional), "link_type":"Directory"|"SingleFile"|"Overlay" (optional)}
/// Returns SkillCommandResult: {"ok":true/false, "error":"..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_add_custom_agent(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };

    if json.is_null() {
        return to_json_cstring(&serde_json::json!({ "error": "Null json" }));
    }

    #[derive(serde::Deserialize)]
    struct AgentOverrideReq {
        source: String,
        skills_path: Option<String>,
        link_type: Option<String>,
    }

    let req: AgentOverrideReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&serde_json::json!({ "error": e })),
    };

    let link_type = match req.link_type.as_deref() {
        Some("SingleFile") => Some(crate::skills::models::LinkType::SingleFile),
        Some("Overlay") => Some(crate::skills::models::LinkType::Overlay),
        Some(_) => Some(crate::skills::models::LinkType::Directory),
        None => None,
    };

    match handle
        .skills
        .registry
        .set_override(&req.source, req.skills_path, link_type)
    {
        Ok(()) => to_json_cstring(&crate::skills::models::SkillCommandResult::ok()),
        Err(e) => to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    }
}

/// Reset an agent skills config to defaults. Takes JSON: {"source":"..."}
/// Returns SkillCommandResult: {"ok":true/false, "error":"..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_remove_custom_agent(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Null handle",
            ))
        }
    };

    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
            "Null json",
        ));
    }

    #[derive(serde::Deserialize)]
    struct SourceReq {
        source: String,
    }

    let req: SourceReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    };

    match handle.skills.registry.reset_override(&req.source) {
        Ok(()) => to_json_cstring(&crate::skills::models::SkillCommandResult::ok()),
        Err(e) => to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    }
}

/// Pull safely (stash + fetch + rebase + stash apply) from git remote.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_git_pull(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    if handle
        .skills
        .git_remote_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git remote URL configured",
        ));
    }
    if handle
        .skills
        .git_token
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git token configured",
        ));
    }
    let token = handle.skills.git_token.clone();
    let user_name = handle.skills.git_user_name.clone();
    let user_email = handle.skills.git_user_email.clone();
    match &mut handle.skills.git {
        Some(git) => match git.pull(
            token.as_deref(),
            user_name.as_deref(),
            user_email.as_deref(),
        ) {
            Ok(status) => to_json_cstring(&status),
            Err(e) => to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
        },
        None => to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git repository",
        )),
    }
}

/// Force pull from git remote, replacing local commits and worktree changes.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_git_force_pull(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    if handle
        .skills
        .git_remote_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git remote URL configured",
        ));
    }
    if handle
        .skills
        .git_token
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git token configured",
        ));
    }
    let token = handle.skills.git_token.clone();
    let user_name = handle.skills.git_user_name.clone();
    let user_email = handle.skills.git_user_email.clone();
    match &mut handle.skills.git {
        Some(git) => match git.force_pull(
            token.as_deref(),
            user_name.as_deref(),
            user_email.as_deref(),
        ) {
            Ok(status) => to_json_cstring(&status),
            Err(e) => to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
        },
        None => to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git repository",
        )),
    }
}

/// Push to git remote. Returns JSON GitStatusInfo.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_git_push(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    if handle
        .skills
        .git_remote_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git remote URL configured",
        ));
    }
    if handle
        .skills
        .git_token
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git token configured",
        ));
    }
    let token = handle.skills.git_token.clone();
    let user_name = handle.skills.git_user_name.clone();
    let user_email = handle.skills.git_user_email.clone();
    match &mut handle.skills.git {
        Some(git) => match git.stage_and_push(
            "skill: sync",
            token.as_deref(),
            user_name.as_deref(),
            user_email.as_deref(),
        ) {
            Ok(status) => to_json_cstring(&status),
            Err(e) => to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
        },
        None => to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git repository",
        )),
    }
}

/// Force push local Skills to the configured remote branch.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_git_force_push(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    if handle
        .skills
        .git_remote_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git remote URL configured",
        ));
    }
    if handle
        .skills
        .git_token
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git token configured",
        ));
    }
    let token = handle.skills.git_token.clone();
    let user_name = handle.skills.git_user_name.clone();
    let user_email = handle.skills.git_user_email.clone();
    match &mut handle.skills.git {
        Some(git) => match git.stage_and_force_push(
            token.as_deref(),
            user_name.as_deref(),
            user_email.as_deref(),
        ) {
            Ok(status) => to_json_cstring(&status),
            Err(e) => to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
        },
        None => to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git repository",
        )),
    }
}

/// Push selected skills to git remote. Takes JSON:
/// {"include_prefixes":["webkong"],"include_skill_ids":["foo"]}.
/// Returns JSON GitStatusInfo.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
/// `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_git_push_filtered(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    if json.is_null() {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error("Null json"));
    }
    if handle
        .skills
        .git_remote_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git remote URL configured",
        ));
    }
    if handle
        .skills
        .git_token
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git token configured",
        ));
    }

    #[derive(serde::Deserialize)]
    struct FilterReq {
        #[serde(default)]
        include_prefixes: Vec<String>,
        #[serde(default)]
        include_skill_ids: Vec<String>,
    }

    let req: FilterReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
    };
    let filter = crate::skills::git_engine::SkillSyncFilter {
        include_prefixes: req.include_prefixes,
        include_skill_ids: req.include_skill_ids,
    };

    let token = handle.skills.git_token.clone();
    let user_name = handle.skills.git_user_name.clone();
    let user_email = handle.skills.git_user_email.clone();
    match &mut handle.skills.git {
        Some(git) => match git.stage_and_push_filtered(
            "skill: sync",
            &filter,
            token.as_deref(),
            user_name.as_deref(),
            user_email.as_deref(),
        ) {
            Ok(status) => to_json_cstring(&status),
            Err(e) => to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
        },
        None => to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git repository",
        )),
    }
}

/// Force push selected Skills. Takes the same filter JSON as `tt_skills_git_push_filtered`.
///
/// # Safety
/// `handle` must be valid and `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_git_force_push_filtered(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    if json.is_null() {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error("Null json"));
    }
    if handle
        .skills
        .git_remote_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git remote URL configured",
        ));
    }
    if handle
        .skills
        .git_token
        .as_deref()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git token configured",
        ));
    }

    #[derive(serde::Deserialize)]
    struct FilterReq {
        #[serde(default)]
        include_prefixes: Vec<String>,
        #[serde(default)]
        include_skill_ids: Vec<String>,
    }

    let req: FilterReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
    };
    let filter = crate::skills::git_engine::SkillSyncFilter {
        include_prefixes: req.include_prefixes,
        include_skill_ids: req.include_skill_ids,
    };
    let token = handle.skills.git_token.clone();
    let user_name = handle.skills.git_user_name.clone();
    let user_email = handle.skills.git_user_email.clone();
    match &mut handle.skills.git {
        Some(git) => match git.stage_and_force_push_filtered(
            &filter,
            token.as_deref(),
            user_name.as_deref(),
            user_email.as_deref(),
        ) {
            Ok(status) => to_json_cstring(&status),
            Err(e) => to_json_cstring(&crate::skills::models::GitStatusInfo::error(&e)),
        },
        None => to_json_cstring(&crate::skills::models::GitStatusInfo::error(
            "No git repository",
        )),
    }
}

/// Check git remote connectivity. Returns JSON GitConnectivity.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_git_connectivity(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    let token = handle.skills.git_token.clone();
    match &handle.skills.git {
        Some(git) => match git.check_connectivity(token.as_deref()) {
            Ok(conn) => to_json_cstring(&conn),
            Err(e) => to_json_cstring(&crate::skills::models::GitConnectivity {
                status: "disconnected".into(),
                message: Some(e),
            }),
        },
        None => to_json_cstring(&crate::skills::models::GitConnectivity {
            status: "disconnected".into(),
            message: Some("No git repository".into()),
        }),
    }
}

/// Set skills configuration. Takes JSON: {"source_root"?: "...", "remote_url"?: "...", "token"?: "...", "platform"?: "github"|"gitlab"|"custom"}
/// All fields are optional; only provided fields are updated.
/// Returns SkillCommandResult: {"ok":true/false, "error":"..."}
///
/// # Safety
/// `handle` must be valid; `json` must be a valid NUL-terminated C string.
#[no_mangle]
pub extern "C" fn tt_skills_set_git_config(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_mut() } {
        Some(h) => h,
        None => {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Null handle",
            ))
        }
    };

    if json.is_null() {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
            "Null json",
        ));
    }

    #[derive(serde::Deserialize)]
    struct ConfigReq {
        source_root: Option<String>,
        remote_url: Option<String>,
        token: Option<String>,
        platform: Option<String>,
        git_branch: Option<String>,
        user_name: Option<String>,
        user_email: Option<String>,
    }

    let req: ConfigReq = match unsafe { from_cstring_json(json) } {
        Ok(r) => r,
        Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
    };

    if let Some(root) = req.source_root {
        let root = root.trim();
        if root.is_empty() {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                "Source root cannot be empty",
            ));
        }
        let path = match crate::skills::agent_config::expand_path(root) {
            Ok(path) => path,
            Err(e) => return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e)),
        };
        if !path.exists() {
            if let Err(e) = std::fs::create_dir_all(&path) {
                return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                    format!("Cannot create source root: {}", e),
                ));
            }
        }
        let mut device_sync = match handle.device_sync.try_lock() {
            Ok(engine) => engine,
            Err(_) => {
                return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                    "Device Sync operation is in progress",
                ))
            }
        };
        if let Err(error) = device_sync.ensure_source_root_change_allowed() {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                error.to_string(),
            ));
        }
        let old_source_root = handle.skills.source_root.clone();
        if let Err(e) = handle.skills.symlink.retarget_source_root_links(
            &old_source_root,
            &path,
            &handle.skills.registry.all(),
        ) {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
        }
        handle.skills.source_root = path.clone();
        handle.skills.source_root_display = root.to_string();
        // Re-init git engine for new path
        handle.skills.git = crate::skills::git_engine::GitEngine::open_or_init(&path).ok();
        if let Some(git) = handle.skills.git.as_ref() {
            if let Err(e) = git.set_sync_branch(&handle.skills.git_branch) {
                return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
            }
        }
        // Re-init scanner and symlink
        handle.skills.scanner = crate::skills::scanner::Scanner::new(path.clone());
        handle.skills.symlink = crate::skills::symlink::SymlinkManager::new(path.clone());
        if let Err(error) = device_sync.set_source_root(path) {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(
                error.to_string(),
            ));
        }
        if let Err(e) = persist_skills_config(&handle.skills.config_dir, &handle.skills) {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
        }
    }

    if let Some(tok) = req.token {
        handle.skills.git_token = Some(tok);
    }

    if let Some(platform) = req.platform {
        handle.skills.git_platform = Some(platform);
    }

    if let Some(branch) = req.git_branch {
        let branch = branch.trim();
        let branch = if branch.is_empty() { "main" } else { branch };
        if let Some(git) = handle.skills.git.as_ref() {
            if let Err(e) = git.set_sync_branch(branch) {
                return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
            }
        } else if let Err(e) = crate::skills::git_engine::GitEngine::validate_sync_branch(branch) {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
        }
        handle.skills.git_branch = branch.to_string();
    }

    if let Some(user_name) = req.user_name {
        let user_name = user_name.trim();
        handle.skills.git_user_name = if user_name.is_empty() {
            None
        } else {
            Some(user_name.to_string())
        };
    }

    if let Some(user_email) = req.user_email {
        let user_email = user_email.trim();
        handle.skills.git_user_email = if user_email.is_empty() {
            None
        } else {
            Some(user_email.to_string())
        };
    }

    if let Some(url) = req.remote_url {
        handle.skills.git_remote_url = Some(url.clone());
        let user_name = handle.skills.git_user_name.clone();
        let user_email = handle.skills.git_user_email.clone();
        if let Err(e) = handle
            .skills
            .ensure_git_initialized_with_identity(user_name.as_deref(), user_email.as_deref())
        {
            return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
        }
        if let Some(ref git) = handle.skills.git {
            if let Err(e) = git.set_remote_url(&url) {
                return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
            }
        }
    }

    if let Err(e) = persist_skills_config(&handle.skills.config_dir, &handle.skills) {
        return to_json_cstring(&crate::skills::models::SkillCommandResult::error(e));
    }

    to_json_cstring(&crate::skills::models::SkillCommandResult::ok())
}

/// Get skills configuration. Returns JSON: {"source_root":"...", "git_remote_url":"...", "git_platform":null|"github"|"gitlab"|"custom", "git_token_configured":false}
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_get_config(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    let (default_git_user_name, default_git_user_email) = handle
        .skills
        .git
        .as_ref()
        .map(|git| git.default_identity())
        .unwrap_or((None, None));
    let config = serde_json::json!({
        "source_root": if handle.skills.source_root_display.is_empty() {
            display_path(&handle.skills.source_root, &handle.home_dir)
        } else {
            handle.skills.source_root_display.clone()
        },
        "git_remote_url": handle.skills.git_remote_url.as_deref().unwrap_or(""),
        "git_platform": handle.skills.git_platform.as_deref().unwrap_or("custom"),
        "git_branch": handle.skills.git_branch,
        "git_token_configured": handle.skills.git_token.is_some(),
        "git_user_name": handle.skills.git_user_name.as_deref().unwrap_or(""),
        "git_user_email": handle.skills.git_user_email.as_deref().unwrap_or(""),
        "default_git_user_name": default_git_user_name.unwrap_or_default(),
        "default_git_user_email": default_git_user_email.unwrap_or_default(),
    });
    to_json_cstring(&config)
}

/// Detect which agents are installed. Returns JSON map: {"claude": true, "codex": false, ...}
/// This is the explicit refresh endpoint, so it intentionally bypasses the
/// short-lived status cache.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null (returns null).
#[no_mangle]
pub extern "C" fn tt_skills_detect_installed(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    let agents = handle.skills.registry.all();
    let results: Vec<(String, bool)> = crate::skills::agent_config::detect_installed_agents_cached(
        &handle.skills.config_dir,
        &agents,
        true,
    );
    let map: std::collections::HashMap<String, bool> = results.into_iter().collect();
    to_json_cstring(&map)
}

// --- Sessions FFI ---

/// Scan all session sources on disk and persist them. Returns JSON
/// `{"ok": true, "count": N}`. Incremental — unchanged files are skipped via
/// stored mtimes.
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null.
#[no_mangle]
pub extern "C" fn tt_sessions_scan(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return to_json_cstring(&serde_json::json!({"ok": false, "error": "Null handle"})),
    };
    run_session_scan(&handle.db, &handle.home_dir)
}

fn run_session_scan(db: &Database, home: &Path) -> *mut c_char {
    match crate::sessions::scan_and_store(db, home) {
        Ok(count) => to_json_cstring(&serde_json::json!({"ok": true, "count": count})),
        Err(e) => to_json_cstring(&serde_json::json!({"ok": false, "error": e})),
    }
}

/// List sessions, optionally filtered by source (empty = all), paginated.
/// Returns a JSON array of `Session`.
///
/// # Safety
/// `handle` must be valid; `source` must be a valid NUL-terminated C string or null.
#[no_mangle]
pub extern "C" fn tt_sessions_list(
    handle: *mut CoreHandle,
    source: *const c_char,
    offset: i32,
    limit: i32,
) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    let source = if source.is_null() {
        String::new()
    } else {
        match unsafe { CStr::from_ptr(source) }.to_str() {
            Ok(s) => s.to_string(),
            Err(_) => String::new(),
        }
    };
    match handle
        .db
        .list_sessions(Some(&source), offset as i64, limit as i64)
    {
        Ok(sessions) => to_json_cstring(&sessions),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Count sessions for a source (empty = all). Returns `{"count": N}`.
///
/// # Safety
/// `handle` must be valid; `source` must be a valid NUL-terminated C string or null.
#[no_mangle]
pub extern "C" fn tt_sessions_count(handle: *mut CoreHandle, source: *const c_char) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    let source = if source.is_null() {
        String::new()
    } else {
        match unsafe { CStr::from_ptr(source) }.to_str() {
            Ok(s) => s.to_string(),
            Err(_) => String::new(),
        }
    };
    match handle.db.count_sessions(Some(&source)) {
        Ok(count) => to_json_cstring(&serde_json::json!({"count": count})),
        Err(_) => std::ptr::null_mut(),
    }
}

/// List the distinct agent sources present in the sessions table. Returns a
/// JSON array of strings. Drives the dynamic agent filter (never hardcoded).
///
/// # Safety
/// `handle` must be a valid pointer from `tt_init`, or null.
#[no_mangle]
pub extern "C" fn tt_sessions_sources(handle: *mut CoreHandle) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return std::ptr::null_mut(),
    };
    match handle.db.list_session_sources() {
        Ok(sources) => to_json_cstring(&sources),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Persist a user-assigned session title override. `title` may be empty to
/// clear the override. Returns `{"ok": true}` or `{"ok": false, "error": ...}`.
///
/// # Safety
/// `handle`, `session_id`, and `title` must be valid NUL-terminated C strings.
#[no_mangle]
pub extern "C" fn tt_sessions_rename(
    handle: *mut CoreHandle,
    session_id: *const c_char,
    title: *const c_char,
) -> *mut c_char {
    let handle = match unsafe { handle.as_ref() } {
        Some(h) => h,
        None => return to_json_cstring(&serde_json::json!({"ok": false, "error": "Null handle"})),
    };
    if session_id.is_null() || title.is_null() {
        return to_json_cstring(&serde_json::json!({"ok": false, "error": "Null argument"}));
    }
    let id = match unsafe { CStr::from_ptr(session_id) }.to_str() {
        Ok(s) => s,
        Err(_) => return to_json_cstring(&serde_json::json!({"ok": false, "error": "Invalid id"})),
    };
    let title = match unsafe { CStr::from_ptr(title) }.to_str() {
        Ok(s) => s,
        Err(_) => {
            return to_json_cstring(&serde_json::json!({"ok": false, "error": "Invalid title"}))
        }
    };
    match handle.db.rename_session(id, title) {
        Ok(()) => to_json_cstring(&serde_json::json!({"ok": true})),
        Err(e) => to_json_cstring(&serde_json::json!({"ok": false, "error": e.to_string()})),
    }
}

// --- Device Sync FFI ---

#[derive(serde::Deserialize)]
struct DeviceSyncPasswordRequest {
    password: crate::device_sync::crypto::SecretString,
}

#[derive(serde::Deserialize)]
struct DeviceSyncMasterKeyRequest {
    master_key_b64: crate::device_sync::crypto::SecretString,
}

#[derive(serde::Deserialize)]
struct DeviceSyncProviderCredentialsRequest {
    profile_id: String,
    password: crate::device_sync::crypto::SecretString,
}

#[derive(serde::Deserialize, Default)]
struct DeviceSyncPreviewRequest {
    #[serde(default)]
    enabled_agent_ids: Vec<String>,
    /// Rebuild mode: allow pushing a fresh root when the remote vault holds
    /// no snapshots but local state still remembers a baseline.
    #[serde(default)]
    rebuild: bool,
}

#[derive(serde::Deserialize)]
struct DeviceSyncTokenRequest {
    preview_token: String,
    #[serde(default)]
    enabled_agent_ids: Vec<String>,
    #[serde(default)]
    rebuild: bool,
}

#[derive(serde::Deserialize)]
struct DeviceSyncTransactionRequest {
    transaction_id: String,
}

fn device_sync_envelope<T: serde::Serialize>(
    result: Result<T, crate::device_sync::DeviceSyncError>,
) -> *mut c_char {
    match result {
        Ok(data) => to_json_cstring(&serde_json::json!({
            "ok": true,
            "data": data,
            "error": null,
        })),
        Err(error) => to_json_cstring(&serde_json::json!({
            "ok": false,
            "data": null,
            "error": error,
        })),
    }
}

fn device_sync_lock_error() -> crate::device_sync::DeviceSyncError {
    crate::device_sync::DeviceSyncError::new(
        crate::device_sync::DeviceSyncErrorCode::OperationInProgress,
        true,
    )
}

fn with_device_sync<T, F>(handle: *mut CoreHandle, operation: F) -> *mut c_char
where
    T: serde::Serialize,
    F: FnOnce(
            &CoreHandle,
            &mut crate::device_sync::DeviceSyncEngine,
        ) -> Result<T, crate::device_sync::DeviceSyncError>
        + std::panic::UnwindSafe,
{
    with_device_sync_internal(handle, operation, true)
}

fn with_device_sync_unblocked<T, F>(handle: *mut CoreHandle, operation: F) -> *mut c_char
where
    T: serde::Serialize,
    F: FnOnce(
            &CoreHandle,
            &mut crate::device_sync::DeviceSyncEngine,
        ) -> Result<T, crate::device_sync::DeviceSyncError>
        + std::panic::UnwindSafe,
{
    with_device_sync_internal(handle, operation, false)
}

fn with_device_sync_internal<T, F>(
    handle: *mut CoreHandle,
    operation: F,
    require_recovery_clear: bool,
) -> *mut c_char
where
    T: serde::Serialize,
    F: FnOnce(
            &CoreHandle,
            &mut crate::device_sync::DeviceSyncEngine,
        ) -> Result<T, crate::device_sync::DeviceSyncError>
        + std::panic::UnwindSafe,
{
    let result = catch_unwind(AssertUnwindSafe(|| {
        let handle = unsafe { handle.as_ref() }.ok_or_else(|| {
            crate::device_sync::DeviceSyncError::new(
                crate::device_sync::DeviceSyncErrorCode::InvalidConfig,
                false,
            )
        })?;
        let mut engine = handle
            .device_sync
            .try_lock()
            .map_err(|_| device_sync_lock_error())?;
        if require_recovery_clear {
            engine.ensure_operation_allowed()?;
        }
        operation(handle, &mut engine)
    }));
    match result {
        Ok(result) => device_sync_envelope(result),
        Err(_) => device_sync_envelope::<serde_json::Value>(Err(
            crate::device_sync::DeviceSyncError::new(
                crate::device_sync::DeviceSyncErrorCode::InternalError,
                false,
            ),
        )),
    }
}

fn with_mutable_device_sync<T, F>(handle: *mut CoreHandle, operation: F) -> *mut c_char
where
    T: serde::Serialize,
    F: FnOnce(
            &mut crate::skills::SkillsCore,
            &mut crate::device_sync::DeviceSyncEngine,
        ) -> Result<T, crate::device_sync::DeviceSyncError>
        + std::panic::UnwindSafe,
{
    let result = catch_unwind(AssertUnwindSafe(|| {
        let handle = unsafe { handle.as_mut() }.ok_or_else(|| {
            crate::device_sync::DeviceSyncError::new(
                crate::device_sync::DeviceSyncErrorCode::InvalidConfig,
                false,
            )
        })?;
        let mut engine = handle
            .device_sync
            .try_lock()
            .map_err(|_| device_sync_lock_error())?;
        engine.ensure_operation_allowed()?;
        operation(&mut handle.skills, &mut engine)
    }));
    match result {
        Ok(result) => device_sync_envelope(result),
        Err(_) => device_sync_envelope::<serde_json::Value>(Err(
            crate::device_sync::DeviceSyncError::new(
                crate::device_sync::DeviceSyncErrorCode::InternalError,
                false,
            ),
        )),
    }
}

/// Return the non-sensitive Device Sync config and local identity envelope.
#[no_mangle]
pub extern "C" fn tt_device_sync_get_config(handle: *mut CoreHandle) -> *mut c_char {
    with_device_sync_unblocked(handle, |_, engine| engine.status())
}

/// Save Device Sync config. Passwords and object-store secrets are not valid
/// fields of this request and are never persisted by the core.
#[no_mangle]
pub extern "C" fn tt_device_sync_set_config(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let config = match parse_device_sync_json::<crate::device_sync::DeviceSyncConfig>(json) {
        Ok(config) => config,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |_, engine| {
        engine.set_config(config)?;
        Ok(engine.config())
    })
}

/// Inject a provider password for this process only. It is intentionally
/// separate from the persisted config request so the secret cannot reach
/// config.json or a snapshot.
#[no_mangle]
pub extern "C" fn tt_device_sync_set_provider_credentials(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncProviderCredentialsRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |_, engine| {
        engine.set_webdav_credentials(
            &request.profile_id,
            request.password.as_str()?,
        )?;
        Ok(serde_json::json!({"configured": true}))
    })
}

/// Clear all provider credentials held by this CoreHandle.
#[no_mangle]
pub extern "C" fn tt_device_sync_clear_provider_credentials(
    handle: *mut CoreHandle,
) -> *mut c_char {
    with_device_sync(handle, |_, engine| {
        engine.clear_provider_credentials()?;
        Ok(serde_json::json!({"cleared": true}))
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_test_connection(handle: *mut CoreHandle) -> *mut c_char {
    with_device_sync(handle, |_, engine| {
        let report = engine.test_connection()?;
        Ok(serde_json::json!({
            "connected": true,
            "provider": report.provider,
            "writable": report.writable,
        }))
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_create_vault(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncPasswordRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |_, engine| {
        let password = request.password.as_str()?;
        engine.create_vault(password)?;
        engine.vault_session()
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_join_vault(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncPasswordRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |_, engine| {
        let password = request.password.as_str()?;
        engine.join_vault(password)?;
        engine.vault_session()
    })
}

/// Restore a master key loaded from the dedicated Swift Keychain item. The
/// request is separate from config and status so the key never becomes
/// persisted JSON state.
#[no_mangle]
pub extern "C" fn tt_device_sync_set_master_key(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncMasterKeyRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync_unblocked(handle, move |_, engine| {
        engine.set_master_key_b64(request.master_key_b64.as_str()?)?;
        Ok(serde_json::json!({"restored": true}))
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_preview_push(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncPreviewRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |handle, engine| {
        engine.preview_push(&handle.skills, &request.enabled_agent_ids, request.rebuild)
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_preview_pull(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncPreviewRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |handle, engine| {
        engine.preview_pull(&handle.skills, &request.enabled_agent_ids)
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_push(handle: *mut CoreHandle, json: *const c_char) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncTokenRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |handle, engine| {
        engine.push(
            &handle.skills,
            &request.enabled_agent_ids,
            &request.preview_token,
            request.rebuild,
        )
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_prepare_apply(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncTokenRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync(handle, move |handle, engine| {
        engine.prepare_apply(&handle.skills, &request.preview_token)
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_commit_apply(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncTransactionRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_mutable_device_sync(handle, move |skills, engine| {
        engine.commit_apply(skills, &request.transaction_id)
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_rollback_apply(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncTransactionRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync_unblocked(handle, move |_, engine| {
        engine.rollback_apply(&request.transaction_id)?;
        Ok(serde_json::json!({"rolled_back": true}))
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_finalize_apply(
    handle: *mut CoreHandle,
    json: *const c_char,
) -> *mut c_char {
    let request = match parse_device_sync_json::<DeviceSyncTransactionRequest>(json) {
        Ok(request) => request,
        Err(error) => return device_sync_envelope::<serde_json::Value>(Err(error)),
    };
    with_device_sync_unblocked(handle, move |_, engine| {
        engine.finalize_apply(&request.transaction_id)?;
        Ok(serde_json::json!({"finalized": true}))
    })
}

#[no_mangle]
pub extern "C" fn tt_device_sync_recover_pending_apply(handle: *mut CoreHandle) -> *mut c_char {
    with_device_sync_unblocked(handle, |_, engine| engine.recover_pending_apply_detailed())
}

#[no_mangle]
pub extern "C" fn tt_device_sync_list_snapshots(handle: *mut CoreHandle) -> *mut c_char {
    with_device_sync(handle, |_, engine| engine.list_snapshots())
}

#[no_mangle]
pub extern "C" fn tt_device_sync_get_status(handle: *mut CoreHandle) -> *mut c_char {
    with_device_sync_unblocked(handle, |_, engine| engine.status())
}

fn parse_device_sync_json<T: serde::de::DeserializeOwned>(
    json: *const c_char,
) -> Result<T, crate::device_sync::DeviceSyncError> {
    if json.is_null() {
        return Err(crate::device_sync::DeviceSyncError::invalid_config(
            "missing JSON request",
        ));
    }
    unsafe { from_cstring_json(json) }
        .map_err(|_| crate::device_sync::DeviceSyncError::invalid_config("invalid JSON request"))
}

// --- Helpers ---

#[derive(serde::Deserialize, serde::Serialize)]
struct PersistedSkillsConfig {
    #[serde(default)]
    source_root: Option<PathBuf>,
    #[serde(default)]
    source_root_raw: Option<String>,
    #[serde(default)]
    git_remote_url: Option<String>,
    #[serde(default)]
    git_platform: Option<String>,
    #[serde(default)]
    git_branch: Option<String>,
    #[serde(default)]
    git_user_name: Option<String>,
    #[serde(default)]
    git_user_email: Option<String>,
}

fn skills_config_path(config_dir: &std::path::Path) -> PathBuf {
    config_dir.join("skills_config.json")
}

/// Move TokenViewer-owned Skill Manager state out of the shared `~/.agents`
/// directory. Files are copied before their legacy counterparts are removed;
/// an existing destination always wins and leaves the legacy file untouched.
fn migrate_skills_manager_config(home_dir: &std::path::Path) -> Result<PathBuf, String> {
    let config_dir = home_dir.join(".tokenviewer").join("skills-manager");
    std::fs::create_dir_all(&config_dir)
        .map_err(|e| format!("Failed to create skills config dir: {}", e))?;

    let legacy_dir = home_dir.join(".agents");
    for (legacy_name, current_name) in [
        ("skills_config.json", "skills_config.json"),
        ("linked_skills.json", "linked_skills.json"),
        ("provider_overrides.json", "agent_overrides.json"),
        ("install_status.json", "install_status.json"),
    ] {
        let legacy_path = legacy_dir.join(legacy_name);
        let current_path = config_dir.join(current_name);
        if !legacy_path.is_file() || current_path.exists() {
            continue;
        }

        std::fs::copy(&legacy_path, &current_path).map_err(|e| {
            format!(
                "Failed to migrate {} to {}: {}",
                legacy_path.display(),
                current_path.display(),
                e
            )
        })?;
        std::fs::remove_file(&legacy_path).map_err(|e| {
            format!(
                "Migrated {}, but failed to remove legacy file: {}",
                legacy_path.display(),
                e
            )
        })?;
    }

    Ok(config_dir)
}

fn load_skills_config(config_dir: &std::path::Path) -> Option<PersistedSkillsConfig> {
    let path = skills_config_path(config_dir);
    let data = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

fn persist_skills_config(
    config_dir: &std::path::Path,
    skills: &crate::skills::SkillsCore,
) -> Result<(), String> {
    std::fs::create_dir_all(config_dir)
        .map_err(|e| format!("Failed to create skills config dir: {}", e))?;
    let config = PersistedSkillsConfig {
        source_root: Some(skills.source_root.clone()),
        source_root_raw: if skills.source_root_display.is_empty() {
            None
        } else {
            Some(skills.source_root_display.clone())
        },
        git_remote_url: skills.git_remote_url.clone(),
        git_platform: skills.git_platform.clone(),
        git_branch: Some(skills.git_branch.clone()),
        git_user_name: skills.git_user_name.clone(),
        git_user_email: skills.git_user_email.clone(),
    };
    let data = serde_json::to_string_pretty(&config)
        .map_err(|e| format!("Failed to serialize skills config: {}", e))?;
    std::fs::write(skills_config_path(config_dir), data)
        .map_err(|e| format!("Failed to write skills config: {}", e))
}

fn display_path(path: &std::path::Path, home_dir: &std::path::Path) -> String {
    if let Ok(relative) = path.strip_prefix(home_dir) {
        let relative = relative.to_string_lossy();
        if relative.is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", relative)
        }
    } else {
        path.to_string_lossy().to_string()
    }
}

/// Validate and unpack the common (handle, from, to) query arguments.
/// Returns None if any pointer is null.
///
/// # Safety
/// Pointers must be valid or null.
unsafe fn unpack_query_args<'a>(
    handle: *mut CoreHandle,
    from: *const c_char,
    to: *const c_char,
) -> Option<(&'a CoreHandle, String, String)> {
    if from.is_null() || to.is_null() {
        return None;
    }
    let handle = handle.as_ref()?;
    let from = CStr::from_ptr(from).to_str().ok()?.to_string();
    let to = CStr::from_ptr(to).to_str().ok()?.to_string();
    Some((handle, from, to))
}

fn to_json_cstring<T: serde::Serialize>(value: &T) -> *mut c_char {
    match serde_json::to_string(value) {
        Ok(json) => CString::new(json)
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Deserialize a JSON value from a C string pointer.
///
/// # Safety
/// `ptr` must be a valid, non-null, NUL-terminated C string.
unsafe fn from_cstring_json<T: serde::de::DeserializeOwned>(
    ptr: *const c_char,
) -> Result<T, String> {
    let s = CStr::from_ptr(ptr)
        .to_str()
        .map_err(|e| format!("Invalid UTF-8: {}", e))?;
    serde_json::from_str(s).map_err(|e| format!("Failed to parse JSON: {}", e))
}

#[cfg(test)]
mod cursor_access_token_tests {
    use super::read_cursor_access_token;

    #[test]
    fn reads_cursor_access_token_from_fixture_db() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ItemTable (key TEXT, value TEXT); \
             INSERT INTO ItemTable (key, value) VALUES ('cursorAuth/accessToken', 'eyJ-test-token');",
        )
        .unwrap();
        drop(conn);

        let token = read_cursor_access_token(db_path.to_str().unwrap());
        assert_eq!(token.as_deref(), Some("eyJ-test-token"));
    }

    #[test]
    fn returns_none_when_db_or_key_missing() {
        let dir = tempfile::TempDir::new().unwrap();

        // Missing database file.
        assert_eq!(
            read_cursor_access_token(dir.path().join("missing.vscdb").to_str().unwrap()),
            None
        );

        // Empty database (no ItemTable).
        let empty = dir.path().join("empty.vscdb");
        let conn = rusqlite::Connection::open(&empty).unwrap();
        conn.execute_batch("CREATE TABLE ItemTable (key TEXT, value TEXT);")
            .unwrap();
        drop(conn);
        assert_eq!(read_cursor_access_token(empty.to_str().unwrap()), None);
    }
}
