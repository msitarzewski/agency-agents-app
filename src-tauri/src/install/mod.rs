//! Install + reconcile — the cross-tool agent state layer (contracts.md §C,
//! systemPatterns.md §2–5). This is the differentiator: the AI tools have no
//! install registry, so the app IS the database.
//!
//! - **ledger** (`installs.json`): every install action we performed.
//! - **reconcile**: diff ledger ↔ disk ↔ corpus-index into the 5 states.
//! - **tools / projects**: detected tools and project-scoped install surfaces.
//!
//! Provenance is by hash-match only — we never mutate agent content. An
//! installed file is "ours/current" when its bytes equal a fresh render of its
//! slug for its tool (the deterministic `render/` layer makes that reproducible).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::Utc;
use tauri::{AppHandle, State};

use crate::corpus;
use crate::error::AppError;
use crate::registry;
use crate::render;
use crate::state::AppState;
use crate::types::{
    AgentDiff, InstallRecord, InstallState, InstalledAgent, ProjectInfo, Tool, ToolInfo,
    ToolVersion, UpdateKind,
};
use crate::util::fs::{atomic_write, read_capped};
use crate::util::process::headless_tokio_command;

/// Cap on an installed agent file we read back during reconciliation.
const MAX_INSTALLED_BYTES: u64 = 4 * 1024 * 1024;

/// Cap on the Hermes plugin's shared roster file. It holds one entry per
/// installed agent (persona bodies included), so it grows with the roster —
/// but it stays far below the agent-file cap.
const MAX_ROSTER_BYTES: u64 = 64 * 1024 * 1024;

// ---------- Hermes router plugin scaffold ----------

/// The plugin's manifest, vendored byte-for-byte from the installed plugin.
const HERMES_PLUGIN_YAML: &str = include_str!("hermes_plugin_scaffold/plugin.yaml");
/// The plugin's Python entry point, vendored byte-for-byte from the
/// installed plugin.
const HERMES_PLUGIN_INIT_PY: &str = include_str!("hermes_plugin_scaffold/__init__.py");

/// The plugin's roster file — the shared JSON array of agent entries.
const HERMES_ROSTER_FILE: &str = "agents.json";

/// True when `tool` installs as a router PLUGIN rather than as per-agent
/// files: one plugin directory holding a shared roster, not N rendered
/// files. Sourced from the registry's `installKind`.
fn tool_is_plugin_kind(tool: &str) -> bool {
    registry::get(tool)
        .map(|m| m.is_plugin_kind())
        .unwrap_or(false)
}

// ---------- Hermes router plugin: shared roster ----------

/// The roster's JSON array, parsed leniently.
///
/// A missing roster file is NOT an error — it means "no agents installed
/// yet", which is the state the plugin boots in. A malformed file IS an
/// error: we must not silently discard a user's roster.
async fn read_roster(path: &Path) -> Result<Vec<serde_json::Value>, AppError> {
    let bytes = match tokio::fs::read(path).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(AppError::Io {
                message: format!("read plugin roster {}: {e}", path.display()),
            })
        }
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    // The roster is agent-authored data (one persona body per entry), so it
    // gets a read cap like any other file we parse.
    if bytes.len() as u64 > MAX_ROSTER_BYTES {
        return Err(AppError::Io {
            message: format!(
                "{} is {} bytes, exceeds cap of {}",
                path.display(),
                bytes.len(),
                MAX_ROSTER_BYTES
            ),
        });
    }
    serde_json::from_slice::<Vec<serde_json::Value>>(&bytes).map_err(|e| AppError::Io {
        message: format!("parse plugin roster {}: {e}", path.display()),
    })
}

/// Write the roster back as pretty JSON with a trailing newline — the same
/// shape the upstream builder emits, so the file stays diff-friendly and
/// round-trips through the catalog's own tooling.
fn roster_bytes(roster: &[serde_json::Value]) -> Result<Vec<u8>, AppError> {
    let mut bytes = serde_json::to_vec_pretty(roster).map_err(|e| AppError::Io {
        message: format!("serialize plugin roster: {e}"),
    })?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Upsert one agent's roster entry, returning the new roster's bytes.
///
/// The entry is keyed by its roster slug (`slugify(frontmatter.name)`), so
/// re-installing the same agent replaces its entry in place and leaves every
/// other entry — and their order — untouched.
///
/// Returns the bytes rather than writing them so the caller can back up the
/// pre-write file first (the roster is shared: rewriting it destroys every
/// other agent's entry bytes as they were).
async fn roster_bytes_with_upsert(
    roster_path: &Path,
    entry: &serde_json::Value,
    slug: &str,
) -> Result<Vec<u8>, AppError> {
    let mut roster = read_roster(roster_path).await?;
    match roster.iter().position(|e| {
        e.get("slug")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s == slug)
    }) {
        Some(index) => roster[index] = entry.clone(),
        None => roster.push(entry.clone()),
    }
    roster_bytes(&roster)
}

/// Remove one agent's roster entry, returning the new roster's bytes.
///
/// `None` means the entry wasn't there — nothing to rewrite.
async fn roster_bytes_without(roster_path: &Path, slug: &str) -> Result<Option<Vec<u8>>, AppError> {
    let mut roster = read_roster(roster_path).await?;
    let before = roster.len();
    roster.retain(|e| {
        !e.get("slug")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s == slug)
    });
    if roster.len() == before {
        return Ok(None); // nothing to remove — the entry was already gone
    }
    Ok(Some(roster_bytes(&roster)?))
}

/// The roster entry for `slug` in `roster`, if present.
fn roster_entry<'a>(roster: &'a [serde_json::Value], slug: &str) -> Option<&'a serde_json::Value> {
    roster.iter().find(|e| {
        e.get("slug")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s == slug)
    })
}

/// The hash of ONE agent's entry inside a plugin's shared roster file.
///
/// The roster is shared by every agent in the tool, so the whole-file hash is
/// useless for reconciliation: writing one agent's entry changes the file's
/// bytes for everyone. This extracts THIS row's entry and hashes it, so two
/// agents sharing one destination reconcile independently.
///
/// The entry is found by its roster slug (`slugify(name)`) — falling back to
/// the catalog filename embedded in `source_path` — so a roster written by the
/// catalog's own builder script (which keys on the name-slug and stores a
/// platform-specific separator in `source_path`) is matched too.
///
/// `None` means "this row's entry is not in the roster" — the file may exist
/// with other agents in it, but THIS agent's entry is gone.
async fn plugin_entry_disk_hash(
    roster_path: &Path,
    corpus_slug: &str,
    roster_slug: Option<&str>,
) -> Option<String> {
    let roster = read_roster(roster_path).await.ok()?;
    let entry = roster_slug
        .and_then(|slug| roster_entry(&roster, slug))
        .or_else(|| {
            // Fall back to the catalog filename the entry was built from.
            roster.iter().find(|e| {
                e.get("source_path")
                    .and_then(|p| p.as_str())
                    .is_some_and(|p| {
                        let stem = p
                            .rsplit(['/', '\\'])
                            .next()
                            .unwrap_or(p)
                            .trim_end_matches(".md");
                        stem == corpus_slug
                    })
            })
        })?;
    Some(plugin_entry_hash(entry))
}

/// The hash a ledger row records for one agent — the hash of the agent's
/// rendered output under the tool's install model.
///
/// For per-agent tools that's the hash of the rendered FILE. For plugin-kind
/// tools (Hermes) it's the hash of the agent's roster ENTRY (see
/// [`plugin_entry_hash`]) — the same value reconciliation compares against.
fn rendered_hash_for(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
) -> Result<String, AppError> {
    if !tool_is_plugin_kind(tool) {
        let (_bytes, hash) = render::render_with_hash(agent, raw, tool)?;
        return Ok(hash);
    }
    let (rendered, _) = render::render_with_hash(agent, raw, tool)?;
    let entry: serde_json::Value = serde_json::from_str(&rendered).map_err(|e| AppError::Io {
        message: format!("parse rendered plugin entry: {e}"),
    })?;
    Ok(plugin_entry_hash(&entry))
}

/// The hash that identifies one agent's roster entry — SHA-256 of the
/// entry's canonical JSON text.
///
/// The plugin keeps every agent in ONE shared file, so a whole-file hash
/// would mark every other agent as "Modified" whenever one entry changed.
/// Hashing the single entry is what makes two agents sharing one destination
/// reconcile independently.
fn plugin_entry_hash(entry: &serde_json::Value) -> String {
    let canonical = serde_json::to_string(entry).unwrap_or_default();
    render::sha256_hex(canonical.as_bytes())
}

/// Bootstrap the plugin scaffold if it isn't there yet.
///
/// Writes `plugin.yaml`, `__init__.py` and an empty `data/agents.json` so
/// the plugin directory is a complete, loadable Hermes plugin from the first
/// install. Existing files are left alone — a user (or the catalog's own
/// builder script) may have customised them, and the scaffold is only a
/// floor, not an authority.
async fn ensure_plugin_scaffold(plugin_dir: &Path) -> Result<(), AppError> {
    let data_dir = plugin_dir.join("data");
    tokio::fs::create_dir_all(&data_dir)
        .await
        .map_err(|e| AppError::Io {
            message: format!("create {}: {e}", data_dir.display()),
        })?;

    let manifest = plugin_dir.join("plugin.yaml");
    if !manifest.exists() {
        atomic_write(&manifest, HERMES_PLUGIN_YAML.as_bytes()).await?;
    }
    let entry_point = plugin_dir.join("__init__.py");
    if !entry_point.exists() {
        atomic_write(&entry_point, HERMES_PLUGIN_INIT_PY.as_bytes()).await?;
    }
    let roster = data_dir.join(HERMES_ROSTER_FILE);
    if !roster.exists() {
        atomic_write(&roster, b"[]\n").await?;
    }
    Ok(())
}

// ---------- Ledger persistence ----------

fn ledger_path(app: &AppHandle) -> Result<PathBuf, AppError> {
    let adir = corpus::app_data_dir(app)?;
    Ok(corpus::state_dir(&adir).join("installs.json"))
}

async fn load_ledger(app: &AppHandle) -> Result<Vec<InstallRecord>, AppError> {
    let path = ledger_path(app)?;
    match tokio::fs::read(&path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| AppError::Io {
            message: format!("parse installs.json: {e}"),
        }),
        Err(_) => Ok(Vec::new()), // no ledger yet — nothing installed
    }
}

async fn save_ledger(app: &AppHandle, records: &[InstallRecord]) -> Result<(), AppError> {
    let path = ledger_path(app)?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| AppError::Io {
                message: format!("create state dir {}: {e}", parent.display()),
            })?;
    }
    let bytes = serde_json::to_vec_pretty(records).map_err(|e| AppError::Io {
        message: format!("serialize installs.json: {e}"),
    })?;
    atomic_write(&path, &bytes).await
}

fn home() -> Result<PathBuf, AppError> {
    dirs::home_dir().ok_or_else(|| AppError::Io {
        message: "cannot resolve home directory".into(),
    })
}

/// User-scope base directory for a tool's installs **and** detection: the
/// per-tool custom path the user configured (e.g. a WSL home) if any, else the
/// OS home. Project-scope installs ignore this — they resolve against the
/// chosen project root. Because the ledger stores the resolved `dest`, reconcile
/// stays correct with no per-tool logic of its own.
async fn tool_home(state: &AppState, tool: &str) -> Result<PathBuf, AppError> {
    let os_home = home()?;
    let base = state
        .settings
        .read()
        .await
        .effective_settings()
        .map(|s| resolve_tool_base(&s.tool_paths, tool, &os_home))
        .unwrap_or(os_home);
    Ok(base)
}

/// Pure per-tool base resolution: a configured, non-empty custom path wins;
/// otherwise the OS home. Split out from [`tool_home`] so it's unit-testable
/// without standing up an `AppState`.
fn resolve_tool_base(
    tool_paths: &std::collections::HashMap<String, String>,
    tool: &str,
    os_home: &Path,
) -> PathBuf {
    tool_paths
        .get(tool)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| os_home.to_path_buf())
}

fn now_iso() -> String {
    Utc::now().to_rfc3339()
}

/// Where overwritten files are preserved before a write replaces them. Lives
/// under app data, NOT inside any tool's agent dir — so the Foreign sweep never
/// mistakes a backup for an installed agent. Every destructive write copies the
/// prior bytes here first, making install/update/restore reversible.
fn backups_dir(app: &AppHandle) -> Result<PathBuf, AppError> {
    let adir = corpus::app_data_dir(app)?;
    Ok(adir.join("backups"))
}

/// Filesystem-safe variant of an RFC3339 timestamp (no colons).
fn fs_stamp(iso: &str) -> String {
    iso.replace([':', '/'], "-")
}

/// Build the ledger record for a render. Shared by the write path
/// (`write_agent_files`) and the no-write Track path so both agree on what a
/// row looks like.
#[allow(clippy::too_many_arguments)]
fn record_for(
    agent: &crate::types::Agent,
    primary_dest: &Path,
    tool: &str,
    project_root: Option<&Path>,
    rendered_hash: String,
    source_hash: &str,
    body_hash: &str,
    corpus_version: &str,
    installed_at: &str,
) -> InstallRecord {
    InstallRecord {
        slug: agent.slug.clone(),
        tool: tool.to_string(),
        scope: render::scope_for(project_root),
        project_path: project_root.map(|p| p.to_string_lossy().to_string()),
        dest: primary_dest.to_string_lossy().to_string(),
        source_hash: source_hash.to_string(),
        body_hash: body_hash.to_string(),
        rendered_hash,
        installed_at: installed_at.to_string(),
        corpus_version: corpus_version.to_string(),
    }
}

/// Copy `dest`'s current bytes into `backup_dir` before it's overwritten, but
/// only if it exists AND differs from the incoming bytes (no-op writes leave no
/// litter). Backup name keeps the original filename + a timestamp so it's
/// human-recoverable. Best-effort within a still-fallible signature: a failed
/// backup aborts the write (we never overwrite what we couldn't preserve).
async fn backup_if_differs(
    dest: &Path,
    new_bytes: &[u8],
    backup_dir: &Path,
    stamp: &str,
) -> Result<(), AppError> {
    let existing = match tokio::fs::read(dest).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(AppError::Io {
                message: format!("read existing file {} before backup: {e}", dest.display()),
            })
        }
    };
    if existing == new_bytes {
        return Ok(()); // identical → not a destructive write
    }
    tokio::fs::create_dir_all(backup_dir)
        .await
        .map_err(|e| AppError::Io {
            message: format!("create backups dir {}: {e}", backup_dir.display()),
        })?;
    let fname = dest
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "agent".into());
    let backup = backup_dir.join(format!("{fname}.{}.bak", fs_stamp(stamp)));
    atomic_write(&backup, &existing).await
}

// ---------- Install / update (shared core) ----------

async fn do_install(
    app: &AppHandle,
    state: &AppState,
    slug: String,
    tool: Tool,
    project_path: Option<String>,
) -> Result<InstallRecord, AppError> {
    let corpus = corpus::ensure_corpus(app, state).await?;
    let agent = corpus.get(&slug).ok_or_else(|| AppError::Io {
        message: format!("unknown agent: {slug}"),
    })?;
    let entry = corpus.entry(&slug).ok_or_else(|| AppError::Io {
        message: format!("no corpus-index entry for {slug}"),
    })?;
    let raw = corpus::read_source(app, &agent.category, &slug).await?;

    let home = tool_home(state, &tool).await?;
    let proot = project_path.as_ref().map(PathBuf::from);
    let backups = backups_dir(app)?;
    let mut ledger = load_ledger(app).await?;
    let existing_dest = ledger
        .iter()
        .find(|r| r.slug == slug && r.tool == tool && r.project_path == project_path)
        .map(|r| PathBuf::from(&r.dest));
    let record = write_agent_files_to(
        &agent,
        &raw,
        &tool,
        &home,
        proot.as_deref(),
        Some(&backups),
        &entry.source_hash,
        &entry.body_hash,
        &corpus.version(),
        &now_iso(),
        existing_dest.as_deref(),
    )
    .await?;

    ledger.retain(|r| !(r.slug == slug && r.tool == tool && r.project_path == project_path));
    ledger.push(record.clone());
    save_ledger(app, &ledger).await?;
    Ok(record)
}

/// Track a recognized on-disk agent into the ledger **without writing anything**
/// (contrast `do_install`, which renders + overwrites). We record the canonical
/// render's hash + the current corpus source/body hashes, but leave the user's
/// file exactly as it is. Reconcile then tells the truth: if the on-disk bytes
/// match the canonical render it shows `Current`; if they differ (older catalog
/// version, or hand-edited) it shows `Modified`, and an explicit Update (which
/// backs up first) reconciles it. This is the safe replacement for "Adopt".
async fn do_track(
    app: &AppHandle,
    state: &AppState,
    slug: String,
    tool: Tool,
    project_path: Option<String>,
) -> Result<InstallRecord, AppError> {
    let corpus = corpus::ensure_corpus(app, state).await?;
    let agent = corpus.get(&slug).ok_or_else(|| AppError::Io {
        message: format!("unknown agent: {slug}"),
    })?;
    let entry = corpus.entry(&slug).ok_or_else(|| AppError::Io {
        message: format!("no corpus-index entry for {slug}"),
    })?;
    let raw = corpus::read_source(app, &agent.category, &slug).await?;

    let home = tool_home(state, &tool).await?;
    let proot = project_path.as_ref().map(PathBuf::from);
    let record = track_agent_record(
        &agent,
        &raw,
        &tool,
        &home,
        proot.as_deref(),
        &entry.source_hash,
        &entry.body_hash,
        &corpus.version(),
        &now_iso(),
    )?;

    let mut ledger = load_ledger(app).await?;
    ledger.retain(|r| !(r.slug == slug && r.tool == tool && r.project_path == project_path));
    ledger.push(record.clone());
    save_ledger(app, &ledger).await?;
    Ok(record)
}

/// Build a ledger record for Track: compute the canonical render's hash and the
/// destination, but write NOTHING. Pure (Tauri-free) so it's unit-testable
/// against a tempdir — and the test can assert no file appears.
#[allow(clippy::too_many_arguments)]
fn track_agent_record(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
    source_hash: &str,
    body_hash: &str,
    corpus_version: &str,
    installed_at: &str,
) -> Result<InstallRecord, AppError> {
    let rendered_hash = rendered_hash_for(agent, raw, tool)?;
    let paths = candidate_dests(agent, raw, tool, home, project_root)?;
    let primary = paths.iter().find(|p| p.exists()).unwrap_or(&paths[0]);
    Ok(record_for(
        agent,
        primary,
        tool,
        project_root,
        rendered_hash,
        source_hash,
        body_hash,
        corpus_version,
        installed_at,
    ))
}

/// Possible physical destinations for one logical install. App-authored files
/// historically used the catalog filename slug; upstream `convert.sh` uses
/// `slugify(name)` for transform tools. Recognize both without changing the
/// catalog's stable identity.
fn candidate_dests(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
) -> Result<Vec<PathBuf>, AppError> {
    // Plugin-kind tools (Hermes) keep every agent in ONE shared roster file,
    // so there is exactly one destination regardless of the agent's slug.
    if tool_is_plugin_kind(tool) {
        return Ok(vec![plugin_roster_path(tool, home, project_root)?]);
    }
    let mut paths = render::dests(tool, &agent.slug, home, project_root)?;
    let conversion_slug = render::output_slug(agent, raw, tool);
    if conversion_slug != agent.slug {
        for path in render::dests(tool, &conversion_slug, home, project_root)? {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    Ok(paths)
}

/// The plugin directory for a plugin-kind tool, resolved against the tool's
/// install base (the per-tool custom path if configured, else the OS home).
///
/// Plugin-kind tools are user-scope only, so the registry's `dest.user`
/// template is the source of truth; the roster lives in its `data/` subdir.
fn plugin_dir(tool: &str, home: &Path, project_root: Option<&Path>) -> Result<PathBuf, AppError> {
    let dest = registry::get(tool)
        .and_then(|m| m.dest.as_ref())
        .ok_or_else(|| AppError::Io {
            message: format!("tool '{tool}' has no destination template"),
        })?;
    let (templates, root): (&[String], &Path) = match project_root {
        Some(p) => (&dest.project, p),
        None => (&dest.user, home),
    };
    let template = templates.first().ok_or_else(|| AppError::Io {
        message: format!("tool '{tool}' has no destination template for this scope"),
    })?;
    Ok(root.join(template))
}

/// The shared roster file inside a plugin-kind tool's plugin directory.
fn plugin_roster_path(
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
) -> Result<PathBuf, AppError> {
    Ok(plugin_dir(tool, home, project_root)?
        .join("data")
        .join(HERMES_ROSTER_FILE))
}

/// True when the tool's per-agent unit is a directory (`{slug}/LEAF`) rather
/// than a bare `{slug}.ext` file — i.e. a dest template has a `/` right after
/// `{slug}`. skill-md tools (Antigravity, Osaurus) are dir-units.
fn tool_is_dir_unit(tool: &str) -> bool {
    let Some(meta) = crate::registry::get(tool) else {
        return false;
    };
    let Some(dest) = meta.dest.as_ref() else {
        return false;
    };
    dest.user.iter().chain(dest.project.iter()).any(|t| {
        t.split_once("{slug}")
            .is_some_and(|(_, after)| after.starts_with('/'))
    })
}

/// Back up divergent files, then remove every existing physical destination.
/// Backup is a separate first pass so a preservation failure cannot occur after
/// an earlier destination has already been deleted.
async fn remove_agent_files(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
    ledger_dest: Option<&Path>,
    backup_dir: &Path,
    stamp: &str,
) -> Result<(), AppError> {
    // Plugin-kind tools (Hermes): remove THIS agent's roster entry and leave
    // the plugin scaffold in place. The plugin stays loadable with an empty
    // (or partial) roster, which is exactly the state Hermes expects.
    if tool_is_plugin_kind(tool) {
        return remove_plugin_entry(
            agent,
            raw,
            tool,
            home,
            project_root,
            ledger_dest,
            backup_dir,
            stamp,
        )
        .await;
    }
    let (canonical, _) = render::render_with_hash(agent, raw, tool)?;
    let mut paths = candidate_dests(agent, raw, tool, home, project_root)?;
    if let Some(path) = ledger_dest {
        let path = path.to_path_buf();
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    let existing: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
    for (index, path) in existing.iter().enumerate() {
        let backup_stamp = format!("{stamp}-{index}");
        backup_if_differs(path, canonical.as_bytes(), backup_dir, &backup_stamp).await?;
    }
    // Dir-unit tools (skill-md: Antigravity, Osaurus) install each agent as
    // `<slug>/SKILL.md`. Removing only the leaf file orphans the now-empty
    // `<slug>/` dir, which the reconcile scan re-surfaces as an untracked
    // phantom (#60). Prune the agent dir after deleting the file. `remove_dir`
    // is empty-only, so a dir a user dropped their own files into is left be.
    let dir_unit = tool_is_dir_unit(tool);
    for path in existing {
        remove_file_strict(&path).await?;
        if dir_unit {
            if let Some(agent_dir) = path.parent() {
                let _ = tokio::fs::remove_dir(agent_dir).await;
            }
        }
    }
    Ok(())
}

async fn remove_file_strict(path: &Path) -> Result<(), AppError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(AppError::Io {
            message: format!("remove agent file {}: {e}", path.display()),
        }),
    }
}

/// Render + write the agent file(s) and build the ledger record. Pure of Tauri
/// (`home`/`project_root` passed explicitly) so the full render→write→record
/// path is unit-testable against a tempdir. Returns the record; caller persists
/// it to the ledger.
///
/// When `backup_dir` is `Some`, any existing dest whose bytes differ from the
/// incoming render is copied there before being overwritten — every destructive
/// write is reversible. `None` skips backups (only for callers that have already
/// guaranteed there's nothing to preserve).
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
async fn write_agent_files(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
    backup_dir: Option<&Path>,
    source_hash: &str,
    body_hash: &str,
    corpus_version: &str,
    installed_at: &str,
) -> Result<InstallRecord, AppError> {
    write_agent_files_to(
        agent,
        raw,
        tool,
        home,
        project_root,
        backup_dir,
        source_hash,
        body_hash,
        corpus_version,
        installed_at,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn write_agent_files_to(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
    backup_dir: Option<&Path>,
    source_hash: &str,
    body_hash: &str,
    corpus_version: &str,
    installed_at: &str,
    preferred_dest: Option<&Path>,
) -> Result<InstallRecord, AppError> {
    // Plugin-kind tools (Hermes) don't write per-agent files: they upsert the
    // agent's entry into the plugin's shared roster. Handled first so the
    // per-file write path below stays a pure "one file per agent" model.
    if tool_is_plugin_kind(tool) {
        return write_plugin_entry(
            agent,
            raw,
            tool,
            home,
            project_root,
            backup_dir,
            source_hash,
            body_hash,
            corpus_version,
            installed_at,
        )
        .await;
    }
    let (bytes, rendered_hash) = render::render_with_hash(agent, raw, tool)?;
    let mut paths = render::dests(tool, &agent.slug, home, project_root)?;
    // Keep an existing install's filename variant (source slug vs converted
    // slug), but only while that path is still a valid destination for the
    // tool. A path the tool no longer reads (ZCode's user dir moved from
    // ~/.config/zcode/agents to ~/.zcode/agents) must not pin updates there.
    let valid = candidate_dests(agent, raw, tool, home, project_root)?;
    let preferred_dest = preferred_dest.filter(|p| valid.iter().any(|v| v == p));
    if let Some(preferred) = preferred_dest {
        if paths.len() == 1 {
            paths[0] = preferred.to_path_buf();
        } else if let Some(index) = paths.iter().position(|p| p == preferred) {
            paths.swap(0, index);
        }
    }
    for dest in &paths {
        if let Some(bdir) = backup_dir {
            backup_if_differs(dest, bytes.as_bytes(), bdir, installed_at).await?;
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| AppError::Io {
                    message: format!("create {}: {e}", parent.display()),
                })?;
        }
        atomic_write(dest, bytes.as_bytes()).await?;
    }
    Ok(record_for(
        agent,
        &paths[0],
        tool,
        project_root,
        rendered_hash,
        source_hash,
        body_hash,
        corpus_version,
        installed_at,
    ))
}

/// Install one agent into a plugin-kind tool's shared roster.
///
/// The plugin directory is bootstrapped on first install (scaffold + empty
/// roster), then the agent's rendered entry is upserted into
/// `data/agents.json` keyed by its roster slug.
///
/// The ledger row's `dest` is the roster file (the ONE physical path every
/// agent in this tool shares) and its `rendered_hash` is the hash of THIS
/// agent's entry — not of the whole file. That is what lets reconciliation
/// tell two agents sharing one destination apart: a change to one entry
/// doesn't mark the other as modified.
#[allow(clippy::too_many_arguments)]
async fn write_plugin_entry(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
    backup_dir: Option<&Path>,
    source_hash: &str,
    body_hash: &str,
    corpus_version: &str,
    installed_at: &str,
) -> Result<InstallRecord, AppError> {
    let (rendered, _) = render::render_with_hash(agent, raw, tool)?;
    let entry: serde_json::Value = serde_json::from_str(&rendered).map_err(|e| AppError::Io {
        message: format!("parse rendered plugin entry: {e}"),
    })?;
    let roster_slug = render::hermes_roster_slug(raw);

    let dir = plugin_dir(tool, home, project_root)?;
    ensure_plugin_scaffold(&dir).await?;
    let roster_path = dir.join("data").join(HERMES_ROSTER_FILE);

    let new_bytes = roster_bytes_with_upsert(&roster_path, &entry, &roster_slug).await?;

    // Back up the roster before the rewrite (the file is shared by every
    // agent in this tool, so a rewrite destroys every entry's previous bytes).
    // A no-op rewrite (identical bytes) leaves no litter.
    if let Some(bdir) = backup_dir {
        backup_if_differs(&roster_path, &new_bytes, bdir, installed_at).await?;
    }
    atomic_write(&roster_path, &new_bytes).await?;

    Ok(record_for(
        agent,
        &roster_path,
        tool,
        project_root,
        plugin_entry_hash(&entry),
        source_hash,
        body_hash,
        corpus_version,
        installed_at,
    ))
}

/// Remove one agent's entry from a plugin-kind tool's shared roster.
///
/// The plugin scaffold (manifest + entry point) is deliberately LEFT IN
/// PLACE: Hermes keeps working with an empty roster, and ripping out the
/// plugin would disable the other agents' tools for the user. Only the
/// agent's own entry is removed.
#[allow(clippy::too_many_arguments)]
async fn remove_plugin_entry(
    _agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    home: &Path,
    project_root: Option<&Path>,
    ledger_dest: Option<&Path>,
    backup_dir: &Path,
    stamp: &str,
) -> Result<(), AppError> {
    let roster_slug = render::hermes_roster_slug(raw);
    // Prefer the recorded destination (the ledger knows exactly which file we
    // wrote), falling back to the canonical roster path.
    let roster_path = match ledger_dest {
        Some(dest) if dest.exists() => dest.to_path_buf(),
        _ => plugin_roster_path(tool, home, project_root)?,
    };
    if !roster_path.exists() {
        return Ok(()); // nothing installed — nothing to remove
    }
    let Some(new_bytes) = roster_bytes_without(&roster_path, &roster_slug).await? else {
        return Ok(()); // entry already gone
    };
    backup_if_differs(&roster_path, &new_bytes, backup_dir, stamp).await?;
    atomic_write(&roster_path, &new_bytes).await?;
    Ok(())
}

// ---------- Reconciliation core (pure, testable) ----------

/// Classify one ledger row given what's on disk now and the current corpus
/// source hash for that slug. `disk` is `None` when the file is gone, else the
/// SHA-256 of its current bytes. See systemPatterns.md §4.
fn classify(
    disk: Option<&str>,
    rendered_hash: &str,
    record_source: &str,
    corpus_source: Option<&str>,
) -> InstallState {
    match disk {
        None => InstallState::Removed,
        Some(h) if h != rendered_hash => InstallState::Modified,
        Some(_) => match corpus_source {
            Some(cs) if cs == record_source => InstallState::Current,
            Some(_) => InstallState::Outdated,
            // Agent no longer in the corpus (e.g. removed upstream): the file
            // still matches what we wrote, so treat it as current, not stale.
            None => InstallState::Current,
        },
    }
}

/// A `Current` install whose source agent is unchanged can still be stale if
/// the renderer has changed since it was written (a fix to how a tool's file
/// is generated). The file on disk still matches the hash we recorded, so it
/// is not `Modified`; a fresh render of the same source differs, so an update
/// is available. Pure for testing; `fresh_render` is `None` when the agent or
/// its source is unavailable, which never upgrades the state.
fn renderer_outdated(
    state: InstallState,
    recorded_render: &str,
    fresh_render: Option<&str>,
) -> bool {
    state == InstallState::Current && fresh_render.is_some_and(|fresh| fresh != recorded_render)
}

/// True if `file_bytes` are byte-identical to the canonical render of `agent`
/// for `tool`. Pure (no I/O) so it's unit-testable. When they match, the file
/// on disk IS this agent verbatim — there's nothing to "adopt"; reconcile can
/// treat it as `Current` even if we didn't install it.
fn bytes_match_render(
    agent: &crate::types::Agent,
    raw: &str,
    tool: &str,
    file_bytes: &[u8],
) -> bool {
    match render::render_with_hash(agent, raw, tool) {
        Ok((_, expected)) => render::sha256_hex(file_bytes) == expected,
        Err(_) => false,
    }
}

// ---------- Tool detection ----------

fn detect(tool: &str, home: &Path) -> (bool, Option<String>) {
    // Registry-driven: detected if ANY of the tool's `detect.dirs` exists under
    // `home`; the agents dir comes from `detect.agentsDir`. Recognized-only tools
    // (no `detect` block) → (false, None).
    let Some(det) = registry::get(tool).and_then(|m| m.detect.as_ref()) else {
        return (false, None);
    };
    let detected = det.dirs.iter().any(|d| home.join(d).exists());
    let agents_dir = det
        .agents_dir
        .as_ref()
        .map(|sub| home.join(sub).to_string_lossy().to_string());
    (detected, agents_dir)
}

/// The tools Phase 2 can install to — the wired (installable) registry ids, in
/// registry order. Sourced from the embedded JSON so adding a tool is adding a
/// file, not editing this list.
fn supported() -> Vec<&'static str> {
    registry::wired().map(|m| m.id.as_str()).collect()
}

// ---------- Tauri commands ----------

/// Install (or re-install) `slug` into `tool`. For project-scoped tools pass
/// the project root in `project_path`. Returns the ledger record.
#[tauri::command]
pub async fn install_agent(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    tool: Tool,
    project_path: Option<String>,
) -> Result<InstallRecord, AppError> {
    do_install(&app, &state, slug, tool, project_path).await
}

/// Update an install to the current corpus version (re-render + write). The
/// prior file is backed up first (see `do_install`), so an Update applied to a
/// Modified file preserves the user's edits in `backups/` before restoring the
/// canonical render. Separate command from install for intent + UX.
#[tauri::command]
pub async fn update_agent(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    tool: Tool,
    project_path: Option<String>,
) -> Result<InstallRecord, AppError> {
    do_install(&app, &state, slug, tool, project_path).await
}

/// Track a recognized Foreign install into the ledger **non-destructively** —
/// we record provenance but never write to the user's file. This is the safe
/// replacement for the old "Adopt" (which overwrote the on-disk file). After
/// tracking, reconcile shows `Current` if the file already matches the canonical
/// render, or `Modified` if it differs (then an explicit Update reconciles it).
#[tauri::command]
pub async fn track_agent(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    tool: Tool,
    project_path: Option<String>,
) -> Result<InstallRecord, AppError> {
    do_track(&app, &state, slug, tool, project_path).await
}

/// Diff what's on disk against the canonical render the app would write — powers
/// "review before Update" without touching any file.
#[tauri::command]
pub async fn agent_diff(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    tool: Tool,
    project_path: Option<String>,
) -> Result<AgentDiff, AppError> {
    let corpus = corpus::ensure_corpus(&app, &state).await?;
    let agent = corpus.get(&slug).ok_or_else(|| AppError::Io {
        message: format!("unknown agent: {slug}"),
    })?;
    let raw = corpus::read_source(&app, &agent.category, &slug).await?;
    let (proposed, _hash) = render::render_with_hash(&agent, &raw, &tool)?;

    let home = tool_home(&state, &tool).await?;
    let proot = project_path.as_ref().map(PathBuf::from);
    let ledger = load_ledger(&app).await?;
    let ledger_dest = ledger
        .iter()
        .find(|r| r.slug == slug && r.tool == tool && r.project_path == project_path)
        .map(|r| PathBuf::from(&r.dest));
    let candidates = candidate_dests(&agent, &raw, &tool, &home, proot.as_deref())?;
    let dest = ledger_dest
        .as_ref()
        .or_else(|| candidates.iter().find(|p| p.exists()))
        .unwrap_or(&candidates[0]);
    // Plugin-kind tools (Hermes) keep every agent in ONE shared roster file,
    // so the diff must compare THIS agent's entry, not the whole file —
    // otherwise every agent would look different from every other.
    let on_disk = if tool_is_plugin_kind(&tool) {
        let roster_slug = render::hermes_roster_slug(&raw);
        let roster = read_roster(dest).await.unwrap_or_default();
        roster_entry(&roster, &roster_slug)
            .map(|entry| serde_json::to_string_pretty(entry).unwrap_or_default())
    } else {
        match read_capped(dest, MAX_INSTALLED_BYTES).await {
            Ok(b) => Some(String::from_utf8_lossy(&b).into_owned()),
            Err(_) => None,
        }
    };
    let differs = on_disk.as_deref() != Some(proposed.as_str());
    Ok(AgentDiff {
        slug,
        tool,
        project_path,
        dest: dest.to_string_lossy().to_string(),
        on_disk,
        proposed,
        differs,
    })
}

/// Uninstall: remove the written file(s) and the ledger row.
#[tauri::command]
pub async fn uninstall_agent(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    tool: Tool,
    project_path: Option<String>,
) -> Result<(), AppError> {
    let corpus = corpus::ensure_corpus(&app, &state).await?;
    let agent = corpus.get(&slug).ok_or_else(|| AppError::Io {
        message: format!("unknown agent: {slug}"),
    })?;
    let raw = corpus::read_source(&app, &agent.category, &slug).await?;
    let home = tool_home(&state, &tool).await?;
    let proot = project_path.as_ref().map(PathBuf::from);
    let mut ledger = load_ledger(&app).await?;
    let ledger_dest = ledger
        .iter()
        .find(|r| r.slug == slug && r.tool == tool && r.project_path == project_path)
        .map(|r| PathBuf::from(&r.dest));
    remove_agent_files(
        &agent,
        &raw,
        &tool,
        &home,
        proot.as_deref(),
        ledger_dest.as_deref(),
        &backups_dir(&app)?,
        &now_iso(),
    )
    .await?;
    ledger.retain(|r| !(r.slug == slug && r.tool == tool && r.project_path == project_path));
    save_ledger(&app, &ledger).await?;
    Ok(())
}

/// Forget a project WITHOUT touching the files on disk: drop every ledger row
/// whose `project_path` matches, then save. The agent/skill files this app
/// wrote stay exactly where they are — this only makes the app stop tracking
/// them, so the project leaves the Projects list (the Foreign sweep re-scans
/// only project roots the ledger still references, so dropped rows don't come
/// back). Callers that want the files gone use `uninstall_agent` per row first.
#[tauri::command]
pub async fn project_forget(app: AppHandle, project_path: String) -> Result<(), AppError> {
    let mut ledger = load_ledger(&app).await?;
    prune_project_rows(&mut ledger, &project_path);
    save_ledger(&app, &ledger).await?;
    Ok(())
}

/// Drop every ledger row whose `project_path` matches, keeping all others
/// (other projects AND user-global rows). Pure so it's unit-testable without an
/// AppHandle; the command just wraps it with load/save.
fn prune_project_rows(records: &mut Vec<InstallRecord>, project_path: &str) {
    records.retain(|r| r.project_path.as_deref() != Some(project_path));
}

/// The reconciled Library view — every ledger row resolved against disk +
/// corpus into one of the 5 states.
#[tauri::command]
pub async fn installs_reconcile(
    app: AppHandle,
    state: State<'_, AppState>,
    project_roots: Vec<String>,
) -> Result<Vec<InstalledAgent>, AppError> {
    let corpus = corpus::ensure_corpus(&app, &state).await?;
    let mut ledger = load_ledger(&app).await?;
    let mut out = Vec::with_capacity(ledger.len());
    for r in &ledger {
        let dest = PathBuf::from(&r.dest);
        // Plugin-kind tools (Hermes) keep every agent in ONE shared roster
        // file, so a whole-file hash would mark EVERY agent Modified
        // whenever any one entry changed. Hash THIS row's entry instead.
        let plugin_kind = tool_is_plugin_kind(&r.tool);
        let disk_hash = if plugin_kind {
            // The roster is keyed by the agent's name-slug, which the corpus
            // slug alone doesn't reveal — resolve it from the source when we
            // can, so the right entry is found.
            let roster_slug = match corpus.get(&r.slug) {
                Some(agent) => match corpus::read_source(&app, &agent.category, &r.slug).await {
                    Ok(raw) => Some(render::hermes_roster_slug(&raw)),
                    Err(_) => None,
                },
                None => None,
            };
            plugin_entry_disk_hash(&dest, &r.slug, roster_slug.as_deref()).await
        } else if dest.exists() {
            read_capped(&dest, MAX_INSTALLED_BYTES)
                .await
                .ok()
                .map(|b| render::sha256_hex(&b))
        } else {
            None
        };
        let centry = corpus.entry(&r.slug);
        let corpus_source = centry.as_ref().map(|e| e.source_hash.as_str());
        let mut st = classify(
            disk_hash.as_deref(),
            &r.rendered_hash,
            &r.source_hash,
            corpus_source,
        );
        // Re-render an unchanged agent to catch renderer fixes: without this an
        // install written by an older renderer stays `Current` forever.
        let mut renderer_changed = false;
        if st == InstallState::Current {
            if let Some(agent) = corpus.get(&r.slug) {
                let fresh = match corpus::read_source(&app, &agent.category, &r.slug).await {
                    Ok(raw) => rendered_hash_for(&agent, &raw, &r.tool).ok(),
                    Err(_) => None,
                };
                if renderer_outdated(st, &r.rendered_hash, fresh.as_deref()) {
                    st = InstallState::Outdated;
                    renderer_changed = true;
                }
            }
        }
        // Cosmetic vs substantive: only meaningful when Outdated. Body unchanged
        // upstream → the update is metadata-only. A renderer change counts as
        // substantive: it can decide whether the tool loads the agent at all.
        let update_kind = if st == InstallState::Outdated {
            let cur_body = centry.as_ref().map(|e| e.body_hash.as_str());
            Some(
                if !renderer_changed && cur_body == Some(r.body_hash.as_str()) {
                    UpdateKind::Cosmetic
                } else {
                    UpdateKind::Substantive
                },
            )
        } else {
            None
        };
        let name = corpus
            .get(&r.slug)
            .map(|a| a.name)
            .unwrap_or_else(|| r.slug.clone());
        out.push(InstalledAgent {
            slug: r.slug.clone(),
            name,
            tool: r.tool.clone(),
            scope: r.scope,
            project_path: r.project_path.clone(),
            dest: r.dest.clone(),
            state: st,
            update_kind,
            tracked: true,
        });
    }

    // Foreign sweep: files on disk we did NOT install but recognize as corpus
    // agents (slug matches a known agent). A file that is BYTE-IDENTICAL to the
    // canonical render IS that agent, verbatim — installed outside the app (e.g.
    // the CLI install.sh), but in sync. We surface it as `Current` (nothing to
    // decide). Only a recognized-but-DIFFERENT file (older version, or
    // hand-edited) stays `Foreign` and asks for a look. Scans each supported
    // tool's dir(s) — user dirs + every project dir in the ledger.
    let ledger_keys: std::collections::HashSet<(String, Tool, Option<String>)> = ledger
        .iter()
        .map(|r| (r.slug.clone(), r.tool.clone(), r.project_path.clone()))
        .collect();
    // Every project root we know about: ledger dirs UNION the caller's registered
    // project roots. The latter is why a just-added folder (or one whose rows were
    // dropped by "Remove from app only") re-surfaces its on-disk agents instead of
    // staying invisible until something new is installed into it.
    let project_dirs: Vec<PathBuf> = ledger
        .iter()
        .filter_map(|r| r.project_path.clone())
        .chain(project_roots)
        .collect::<std::collections::BTreeSet<String>>()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    // Byte-perfect foreign matches are adopted into the ledger (see below) —
    // collect the new rows here and persist them once after the sweep.
    let mut adopted: Vec<InstallRecord> = Vec::new();
    let mut adopted_seen: std::collections::HashSet<(String, Tool, Option<String>)> =
        std::collections::HashSet::new();
    for tool in supported() {
        // Resolve each tool against its own base (honors a per-tool custom
        // path, e.g. a WSL home), so the sweep looks where the tool lives.
        let home = tool_home(&state, tool).await?;
        // Some tools namespace the output slug (e.g. Osaurus dirs are
        // `agency-<slug>`); strip it before recognizing the agent.
        let prefix = crate::registry::get(tool)
            .and_then(|m| m.slug_prefix.as_deref())
            .unwrap_or("");
        // Dual-scope tools are scanned in BOTH places: the user-global dir (key
        // None) AND every project root the ledger knows about (key Some(path)).
        // Each entry: (scope-key, agents-root, suffix-after-`{slug}`).
        let mut scan_roots: Vec<(Option<String>, PathBuf, String)> = Vec::new();
        if render::supports_user(tool) {
            scan_roots.extend(
                agent_units(tool, &home, None)
                    .into_iter()
                    .map(|(d, s)| (None, d, s)),
            );
        }
        if render::supports_project(tool) {
            scan_roots.extend(project_dirs.iter().flat_map(|p| {
                let key = Some(p.to_string_lossy().to_string());
                agent_units(tool, &home, Some(p))
                    .into_iter()
                    .map(move |(d, s)| (key.clone(), d, s))
            }));
        }
        for (proj, agents_root, suffix) in scan_roots {
            let mut rd = match tokio::fs::read_dir(&agents_root).await {
                Ok(r) => r,
                Err(_) => continue,
            };
            // A leading `/` in the suffix means the per-agent unit is a DIRECTORY
            // (e.g. `{slug}/SKILL.md`); otherwise it's a file (`{slug}.md`).
            let dir_unit = suffix.starts_with('/');
            while let Ok(Some(ent)) = rd.next_entry().await {
                let name = ent.file_name();
                let Some(name) = name.to_str() else { continue };
                // Recover the `{slug}` token + the file that holds the canonical
                // bytes. Dir unit: the entry IS the slug dir, bytes at <dir>/<leaf>.
                // File unit: the entry is `<slug><suffix>`.
                let (token, byte_path) = if dir_unit {
                    (
                        name.to_string(),
                        agents_root.join(name).join(suffix.trim_start_matches('/')),
                    )
                } else if name.ends_with(suffix.as_str()) && name.len() > suffix.len() {
                    (
                        name[..name.len() - suffix.len()].to_string(),
                        agents_root.join(name),
                    )
                } else {
                    continue; // not a unit for this template (stray file/dir)
                };
                let cand = token.strip_prefix(prefix).unwrap_or(&token);
                let Some(agent) = corpus
                    .get(cand)
                    .or_else(|| corpus.get_by_conversion_slug(cand))
                else {
                    continue; // unrecognized → not ours to claim
                };
                let slug = agent.slug.clone();
                if ledger_keys.contains(&(slug.clone(), tool.to_string(), proj.clone())) {
                    continue; // already in the ledger
                }
                // Read the on-disk bytes + canonical source once. A byte-perfect
                // match is unambiguously our render, so ADOPT it into the ledger
                // (tracked) — the app then manages it like any install, whether
                // the CLI or the app wrote it. Only agency-catalog agents ever get
                // here (recognized above), so we never claim unrelated files. A
                // recognized-but-DIVERGENT file stays Foreign + untracked.
                let raw = corpus::read_source(&app, &agent.category, &slug).await.ok();
                let disk = read_capped(&byte_path, MAX_INSTALLED_BYTES).await.ok();
                let canonical = matches!(
                    (raw.as_deref(), disk.as_deref()),
                    (Some(rw), Some(db)) if bytes_match_render(&agent, rw, tool, db)
                );
                let mut tracked = false;
                let state = if canonical {
                    if let (Some(rw), Some(entry)) = (raw.as_deref(), corpus.entry(&slug)) {
                        let key = (slug.clone(), tool.to_string(), proj.clone());
                        if !adopted_seen.contains(&key) {
                            if let Ok(rec) = track_agent_record(
                                &agent,
                                rw,
                                tool,
                                &home,
                                proj.as_deref().map(std::path::Path::new),
                                &entry.source_hash,
                                &entry.body_hash,
                                &corpus.version(),
                                &now_iso(),
                            ) {
                                adopted.push(rec);
                                adopted_seen.insert(key);
                            }
                        }
                        tracked = true;
                    }
                    InstallState::Current
                } else {
                    InstallState::Foreign
                };
                out.push(InstalledAgent {
                    slug,
                    name: agent.name.clone(),
                    tool: tool.to_string(),
                    scope: render::scope_for(proj.as_deref().map(std::path::Path::new)),
                    project_path: proj.clone(),
                    dest: byte_path.to_string_lossy().to_string(),
                    state,
                    update_kind: None,
                    tracked,
                });
            }
        }
    }

    // Persist the byte-perfect adoptions in one write. Idempotent: next reconcile
    // finds them in the ledger (skipped by the sweep), so steady state is no write.
    if !adopted.is_empty() {
        ledger.extend(adopted);
        save_ledger(&app, &ledger).await?;
    }

    // Collapse to one row per LOGICAL install (slug, tool, project). Copilot
    // dual-writes to ~/.github and ~/.copilot, so the Foreign sweep finds the
    // same agent twice; other tools could too. One logical install = one row
    // (its Track/Update/Remove already cover every physical dest).
    let mut seen = std::collections::HashSet::new();
    out.retain(|a| seen.insert((a.slug.clone(), a.tool.clone(), a.project_path.clone())));

    Ok(out)
}

/// For the Foreign sweep: each scannable agents-root for a tool, paired with the
/// path suffix that follows `{slug}` in the dest template. The suffix tells the
/// sweep whether a per-agent UNIT is a file (e.g. `.md`) or a directory (e.g.
/// `/SKILL.md`), and where the canonical bytes live inside a dir unit.
///
/// Splitting the TEMPLATE (not a `{slug}`-substituted path) is what makes
/// dir-structured tools work: Osaurus's `.osaurus/skills/{slug}/SKILL.md` scans
/// `.osaurus/skills` instead of a bogus `.osaurus/skills/_probe`.
fn agent_units(tool: &str, home: &Path, project_root: Option<&Path>) -> Vec<(PathBuf, String)> {
    let Some(meta) = crate::registry::get(tool) else {
        return Vec::new();
    };
    let Some(dest) = meta.dest.as_ref() else {
        return Vec::new();
    };
    let (templates, root): (&[String], &Path) = match project_root {
        Some(p) => (&dest.project, p),
        None => (&dest.user, home),
    };
    templates
        .iter()
        .filter_map(|t| {
            t.split_once("{slug}")
                .map(|(before, after)| (root.join(before), after.to_string()))
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// All install records that match a given agent (for the persona detail panel).
#[tauri::command]
pub async fn installs_for_agent(
    app: AppHandle,
    slug: String,
) -> Result<Vec<InstallRecord>, AppError> {
    let ledger = load_ledger(&app).await?;
    Ok(ledger.into_iter().filter(|r| r.slug == slug).collect())
}

/// Detected AI tools + their deployment surface and installed counts.
#[tauri::command]
pub async fn tools_list(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<ToolInfo>, AppError> {
    let ledger = load_ledger(&app).await?;
    let os_home = home()?;
    let supported = supported();
    let mut out = Vec::with_capacity(supported.len());
    for tool in supported {
        let installed_count = ledger.iter().filter(|r| r.tool == tool).count() as u32;
        // Resolve against the per-tool base so detection + user_dest reflect a
        // custom path (e.g. a WSL home). custom_path exposes the override to the
        // UI (None when it equals the OS home).
        let home = tool_home(&state, tool).await?;
        let custom_path = (home != os_home).then(|| home.to_string_lossy().to_string());
        let (detected, user_dest) = detect(tool, &home);
        out.push(ToolInfo {
            tool: tool.to_string(),
            label: render::label(tool),
            detected,
            // Primary/display scope: dual-scope tools read "user" (global-first);
            // Cursor is the project-only exception. Per-install scope is derived
            // from the chosen project root, not this field.
            scope: if render::supports_user(tool) {
                crate::types::Scope::User
            } else {
                crate::types::Scope::Project
            },
            user_dest,
            installed_count,
            custom_path,
        });
    }
    Ok(out)
}

/// Open a path in the OS file manager (Finder / Explorer / xdg-open).
/// Best-effort: returns an error the UI can toast if the path is missing or no
/// opener is available. Used by the Tools panel's "Reveal" affordance.
#[tauri::command]
pub async fn reveal_path(path: String) -> Result<(), AppError> {
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        let program = "open";
        #[cfg(target_os = "windows")]
        let program = "explorer";
        #[cfg(all(unix, not(target_os = "macos")))]
        let program = "xdg-open";
        let mut c = std::process::Command::new(program);
        crate::util::proc::sanitize(&mut c);
        c.arg(&path).status().map(|_| ()).map_err(|e| AppError::Io {
            message: format!("could not open {path}: {e}"),
        })
    })
    .await
    .map_err(|e| AppError::Io {
        message: e.to_string(),
    })?
}

/// The `<bin> --version`-style probe command for a tool, or `None` when we don't
/// know one. Best-effort and uneven by nature — GUI tools may not ship a CLI.
fn version_cmd(tool: &str) -> Option<(&'static str, Vec<&'static str>)> {
    // The registry is cached for the process lifetime (`OnceLock`), so its
    // `&str`s are effectively `'static` — fine to hand to the version probe.
    let v = registry::get(tool)?.version.as_ref()?;
    Some((v.bin.as_str(), v.args.iter().map(String::as_str).collect()))
}

/// First non-empty trimmed line of version output, capped to a sane length.
fn first_version_line(s: &str) -> Option<String> {
    s.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| {
        let capped: String = l.chars().take(48).collect();
        capped
    })
}

async fn probe_version(tool: &str) -> Option<String> {
    let (bin, args) = version_cmd(tool)?;
    let mut command = headless_tokio_command(bin);
    crate::util::proc::sanitize_tokio(&mut command);
    command.args(args);
    let fut = command.output();
    match tokio::time::timeout(std::time::Duration::from_secs(3), fut).await {
        Ok(Ok(o)) if o.status.success() => first_version_line(&String::from_utf8_lossy(&o.stdout))
            .or_else(|| first_version_line(&String::from_utf8_lossy(&o.stderr))),
        _ => None,
    }
}

/// Best-effort version probe across all supported tools, run concurrently with a
/// per-tool timeout. A tool whose binary isn't on PATH (or that has no known
/// version command) comes back as `version: None` — the UI just omits it.
#[tauri::command]
pub async fn tool_versions() -> Result<Vec<ToolVersion>, AppError> {
    let supported = supported();
    let mut handles = Vec::with_capacity(supported.len());
    for tool in supported {
        handles.push(tokio::spawn(async move {
            ToolVersion {
                tool: tool.to_string(),
                version: probe_version(tool).await,
            }
        }));
    }
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(v) = h.await {
            out.push(v);
        }
    }
    Ok(out)
}

/// Project directories we've installed project-scoped agents into.
#[tauri::command]
pub async fn projects_list(app: AppHandle) -> Result<Vec<ProjectInfo>, AppError> {
    let ledger = load_ledger(&app).await?;
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for r in &ledger {
        if let Some(p) = &r.project_path {
            *counts.entry(p.clone()).or_default() += 1;
        }
    }
    Ok(counts
        .into_iter()
        .map(|(path, installed_count)| {
            let label = Path::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.clone());
            ProjectInfo {
                path,
                label,
                installed_count,
            }
        })
        .collect())
}

// ---------- Loadouts (Agentfile) ----------

/// Portable manifest of an install set — "set up a new Mac in one click".
/// JSON so it's diffable + shareable; `tool` uses the camelCase wire value.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Agentfile {
    /// Format version.
    agentfile: u32,
    installs: Vec<LoadoutEntry>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadoutEntry {
    slug: String,
    tool: Tool,
    #[serde(default)]
    project_path: Option<String>,
}

/// Export the current ledger as an Agentfile written to `path`. Returns count.
#[tauri::command]
pub async fn loadout_export(app: AppHandle, path: String) -> Result<u32, AppError> {
    let ledger = load_ledger(&app).await?;
    let installs: Vec<LoadoutEntry> = ledger
        .iter()
        .map(|r| LoadoutEntry {
            slug: r.slug.clone(),
            tool: r.tool.clone(),
            project_path: r.project_path.clone(),
        })
        .collect();
    let n = installs.len() as u32;
    let af = Agentfile {
        agentfile: 1,
        installs,
    };
    let bytes = serde_json::to_vec_pretty(&af).map_err(|e| AppError::Io {
        message: format!("serialize Agentfile: {e}"),
    })?;
    atomic_write(Path::new(&path), &bytes).await?;
    Ok(n)
}

/// Import an Agentfile from `path`, installing every entry. Returns the records
/// that installed successfully (entries that fail — e.g. a project tool whose
/// path no longer exists — are skipped, not fatal).
#[tauri::command]
pub async fn loadout_import(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<Vec<InstallRecord>, AppError> {
    let bytes = read_capped(Path::new(&path), MAX_INSTALLED_BYTES).await?;
    let af: Agentfile = serde_json::from_slice(&bytes).map_err(|e| AppError::Io {
        message: format!("parse Agentfile: {e}"),
    })?;
    let mut out = Vec::with_capacity(af.installs.len());
    for e in af.installs {
        if let Ok(rec) = do_install(&app, &state, e.slug, e.tool, e.project_path).await {
            out.push(rec);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agentfile_roundtrips() {
        let af = Agentfile {
            agentfile: 1,
            installs: vec![
                LoadoutEntry {
                    slug: "a".into(),
                    tool: "claudeCode".to_string(),
                    project_path: None,
                },
                LoadoutEntry {
                    slug: "b".into(),
                    tool: "cursor".to_string(),
                    project_path: Some("/proj".into()),
                },
            ],
        };
        let bytes = serde_json::to_vec(&af).unwrap();
        let s = String::from_utf8_lossy(&bytes);
        assert!(s.contains("\"claudeCode\"") && s.contains("\"projectPath\":\"/proj\""));
        let back: Agentfile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.installs.len(), 2);
        assert_eq!(back.installs[1].tool, "cursor");
    }

    /// A minimal ledger row for the prune test.
    fn row(slug: &str, tool: &str, project: Option<&str>) -> InstallRecord {
        InstallRecord {
            slug: slug.into(),
            tool: tool.to_string(),
            scope: render::scope_for(project.map(Path::new)),
            project_path: project.map(String::from),
            dest: format!("/dest/{slug}"),
            source_hash: String::new(),
            body_hash: String::new(),
            rendered_hash: String::new(),
            installed_at: String::new(),
            corpus_version: String::new(),
        }
    }

    #[test]
    fn prune_project_rows_drops_only_that_project() {
        let mut ledger = vec![
            row("a", "claudeCode", Some("/p1")),
            row("b", "cursor", Some("/p1")),
            row("c", "claudeCode", Some("/p2")),
            row("d", "claudeCode", None), // user-global
        ];
        prune_project_rows(&mut ledger, "/p1");
        // Both /p1 rows gone; the other project + the global row survive.
        assert_eq!(ledger.len(), 2);
        assert!(ledger
            .iter()
            .all(|r| r.project_path.as_deref() != Some("/p1")));
        assert!(ledger
            .iter()
            .any(|r| r.slug == "c" && r.project_path.as_deref() == Some("/p2")));
        assert!(ledger
            .iter()
            .any(|r| r.slug == "d" && r.project_path.is_none()));

        // Forgetting an unknown project changes nothing.
        prune_project_rows(&mut ledger, "/nope");
        assert_eq!(ledger.len(), 2);
    }

    #[test]
    fn classify_states() {
        // file gone
        assert_eq!(classify(None, "r", "s1", Some("s1")), InstallState::Removed);
        // bytes differ from what we wrote → user-edited
        assert_eq!(
            classify(Some("x"), "r", "s1", Some("s1")),
            InstallState::Modified
        );
        // matches our render, corpus unchanged → current
        assert_eq!(
            classify(Some("r"), "r", "s1", Some("s1")),
            InstallState::Current
        );
        // matches our render, corpus advanced → outdated
        assert_eq!(
            classify(Some("r"), "r", "s1", Some("s2")),
            InstallState::Outdated
        );
        // agent gone from corpus but file intact → current
        assert_eq!(classify(Some("r"), "r", "s1", None), InstallState::Current);
    }

    #[test]
    fn renderer_change_makes_a_current_install_outdated() {
        // Same recorded render as a fresh render: still current.
        assert!(!renderer_outdated(InstallState::Current, "r1", Some("r1")));
        // The renderer now writes different bytes for the same source: update.
        assert!(renderer_outdated(InstallState::Current, "r1", Some("r2")));
        // Unknown fresh render (agent or source unavailable): never upgrade.
        assert!(!renderer_outdated(InstallState::Current, "r1", None));
        // Only Current rows are reconsidered; edits and removals win.
        assert!(!renderer_outdated(InstallState::Modified, "r1", Some("r2")));
        assert!(!renderer_outdated(InstallState::Removed, "r1", Some("r2")));
    }

    #[test]
    fn resolve_tool_base_prefers_nonempty_override() {
        use std::collections::HashMap;
        let os = Path::new("/Users/me");
        let mut tp: HashMap<String, String> = HashMap::new();
        // No entry → OS home.
        assert_eq!(
            resolve_tool_base(&tp, "claudeCode", os),
            PathBuf::from("/Users/me")
        );
        // Empty entry is treated as unset → OS home.
        tp.insert("claudeCode".into(), String::new());
        assert_eq!(
            resolve_tool_base(&tp, "claudeCode", os),
            PathBuf::from("/Users/me")
        );
        // Non-empty override wins, and ONLY for that tool.
        tp.insert("claudeCode".into(), "/wsl/home/me".into());
        assert_eq!(
            resolve_tool_base(&tp, "claudeCode", os),
            PathBuf::from("/wsl/home/me")
        );
        assert_eq!(
            resolve_tool_base(&tp, "codex", os),
            PathBuf::from("/Users/me")
        );
    }

    #[test]
    fn agent_units_handles_file_and_dir_tools() {
        let home = std::path::Path::new("/home/u");
        // File-per-agent (Claude): root = ~/.claude/agents, suffix = ".md".
        let claude = agent_units("claudeCode", home, None);
        assert!(
            claude
                .iter()
                .any(|(d, s)| d.ends_with(".claude/agents") && s == ".md"),
            "claude: {claude:?}"
        );
        // Dir-per-agent (Osaurus): the bug was scanning `.osaurus/skills/_probe`.
        // It must scan `.osaurus/skills` with a `/SKILL.md` leaf.
        let osa = agent_units("osaurus", home, None);
        assert_eq!(osa.len(), 1, "osaurus: {osa:?}");
        assert!(
            osa[0].0.ends_with(".osaurus/skills"),
            "osaurus dir: {:?}",
            osa[0].0
        );
        assert_eq!(osa[0].1, "/SKILL.md");
    }

    /// ZCode reads user subagents from ~/.zcode/agents (its Subagents docs);
    /// app v0.3.1 wrote them to ~/.config/zcode/agents. An Update for such an
    /// install must land in the folder ZCode reads, not the recorded old one.
    #[tokio::test]
    async fn update_moves_a_stale_zcode_install_to_the_path_zcode_reads() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\ndescription: Builds UIs.\n---\nBody\n";
        let old = home
            .path()
            .join(".config/zcode/agents/frontend-developer.md");
        let record = write_agent_files_to(
            &agent,
            raw,
            "zcode",
            home.path(),
            None,
            Some(backups.path()),
            "src-1",
            "body-1",
            "v1",
            "2026-10-01T00:00:00Z",
            Some(&old),
        )
        .await
        .unwrap();
        let expected = home.path().join(".zcode/agents/frontend-developer.md");
        assert_eq!(record.dest, expected.to_string_lossy());
        assert!(expected.exists(), "written where ZCode reads subagents");
        assert!(!old.exists(), "the stale recorded path is not recreated");
    }

    fn sample_agent() -> crate::types::Agent {
        crate::types::Agent {
            slug: "frontend-developer".into(),
            name: "Frontend Developer".into(),
            description: "Builds UIs.".into(),
            category: "engineering".into(),
            emoji: None,
            color: Some("blue".into()),
            vibe: None,
            body: "You are a frontend dev.\n".into(),
        }
    }

    /// Full render → write-to-disk → reconcile loop against a tempdir "home".
    #[tokio::test]
    async fn install_writes_then_reconciles_through_states() {
        let home = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\n---\nORIGINAL\n";

        // Codex (user-scoped, TOML transform).
        let rec = write_agent_files(
            &agent,
            raw,
            "codex",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-06-05T00:00:00Z",
        )
        .await
        .unwrap();

        let path = home
            .path()
            .join(".codex")
            .join("agents")
            .join("frontend-developer.toml");
        assert!(path.exists(), "install wrote the file");
        let on_disk = std::fs::read(&path).unwrap();
        let disk_hash = render::sha256_hex(&on_disk);
        assert_eq!(
            disk_hash, rec.rendered_hash,
            "on-disk bytes match recorded render"
        );

        // Reconcile classifications off the real bytes:
        assert_eq!(
            classify(
                Some(&disk_hash),
                &rec.rendered_hash,
                &rec.source_hash,
                Some("src-1")
            ),
            InstallState::Current
        );
        assert_eq!(
            classify(
                Some(&disk_hash),
                &rec.rendered_hash,
                &rec.source_hash,
                Some("src-2")
            ),
            InstallState::Outdated
        );
        assert_eq!(
            classify(
                Some("useredited"),
                &rec.rendered_hash,
                &rec.source_hash,
                Some("src-1")
            ),
            InstallState::Modified
        );
        // delete → Removed
        std::fs::remove_file(&path).unwrap();
        let gone = if path.exists() {
            Some(disk_hash.as_str())
        } else {
            None
        };
        assert_eq!(
            classify(gone, &rec.rendered_hash, &rec.source_hash, Some("src-1")),
            InstallState::Removed
        );
    }

    #[tokio::test]
    async fn claude_code_writes_raw_verbatim() {
        let home = tempfile::tempdir().unwrap();
        let raw = "---\nname: Frontend Developer\ncolor: blue\n---\nVERBATIM BODY\n";
        write_agent_files(
            &sample_agent(),
            raw,
            "claudeCode",
            home.path(),
            None,
            None,
            "s",
            "b",
            "v",
            "t",
        )
        .await
        .unwrap();
        let got = std::fs::read_to_string(home.path().join(".claude/agents/frontend-developer.md"))
            .unwrap();
        assert_eq!(got, raw, "identity tool ships the source unchanged");
    }

    #[tokio::test]
    async fn project_tool_writes_into_project_root() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let rec = write_agent_files(
            &sample_agent(),
            "raw",
            "cursor",
            home.path(),
            Some(proj.path()),
            None,
            "s",
            "b",
            "v",
            "t",
        )
        .await
        .unwrap();
        assert!(proj
            .path()
            .join(".cursor/rules/frontend-developer.mdc")
            .exists());
        assert_eq!(
            rec.project_path.as_deref(),
            Some(proj.path().to_string_lossy().as_ref())
        );
        assert_eq!(rec.scope, crate::types::Scope::Project);
    }

    /// A file byte-identical to the canonical render is recognized as in-sync
    /// (so the Foreign sweep can call it Current); any difference is not.
    #[test]
    fn canonical_render_is_recognized_byte_for_byte() {
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\ncolor: blue\n---\nBODY\n";
        // The exact canonical render matches…
        let (rendered, _h) = render::render_with_hash(&agent, raw, "codex").unwrap();
        assert!(bytes_match_render(
            &agent,
            raw,
            "codex",
            rendered.as_bytes()
        ));
        // …a hand-edited / different file does not.
        assert!(!bytes_match_render(
            &agent,
            raw,
            "codex",
            b"different bytes"
        ));
        // Identity tool (claude-code ships the source verbatim) also matches.
        let (raw_render, _h2) = render::render_with_hash(&agent, raw, "claudeCode").unwrap();
        assert!(bytes_match_render(
            &agent,
            raw,
            "claudeCode",
            raw_render.as_bytes()
        ));
    }

    /// Track records provenance but must NOT create or touch any file.
    #[tokio::test]
    async fn track_writes_no_file() {
        let home = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\n---\nBODY\n";

        let rec = track_agent_record(
            &agent,
            raw,
            "codex",
            home.path(),
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-06-06T00:00:00Z",
        )
        .unwrap();

        let path = home
            .path()
            .join(".codex/agents")
            .join("frontend-developer.toml");
        assert!(!path.exists(), "Track must not write the agent file");
        assert_eq!(
            rec.dest,
            path.to_string_lossy(),
            "record points at the canonical dest"
        );

        // The recorded rendered_hash equals a real render — so if the user's file
        // happens to match it, reconcile yields Current; otherwise Modified.
        let (_b, render_hash) = render::render_with_hash(&agent, raw, "codex").unwrap();
        assert_eq!(rec.rendered_hash, render_hash);
        assert_eq!(
            classify(
                Some(&render_hash),
                &rec.rendered_hash,
                &rec.source_hash,
                Some("src-1")
            ),
            InstallState::Current,
            "a tracked file that matches the canonical render reconciles as Current"
        );
        assert_eq!(
            classify(
                Some("hand-edited"),
                &rec.rendered_hash,
                &rec.source_hash,
                Some("src-1")
            ),
            InstallState::Modified,
            "a tracked file that differs reconciles as Modified (never silently clobbered)"
        );
    }

    #[tokio::test]
    async fn tracked_conversion_slug_update_reuses_existing_destination() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let mut agent = sample_agent();
        agent.slug = "engineering-frontend-developer".into();
        let raw = "---\nname: Frontend Developer\ndescription: Builds UIs.\n---\nBODY\n";
        let conversion_dest = home
            .path()
            .join(".codex/agents")
            .join("frontend-developer.toml");
        std::fs::create_dir_all(conversion_dest.parent().unwrap()).unwrap();
        std::fs::write(&conversion_dest, b"OLDER CLI OUTPUT").unwrap();

        let tracked = track_agent_record(
            &agent,
            raw,
            "codex",
            home.path(),
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-06-12T00:00:00Z",
        )
        .unwrap();
        assert_eq!(tracked.dest, conversion_dest.to_string_lossy());

        write_agent_files_to(
            &agent,
            raw,
            "codex",
            home.path(),
            None,
            Some(backups.path()),
            "src-2",
            "body-2",
            "v2",
            "2026-06-12T01:00:00Z",
            Some(&conversion_dest),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(&conversion_dest).unwrap(),
            render::render(&agent, raw, "codex").unwrap()
        );
        assert!(
            !home
                .path()
                .join(".codex/agents/engineering-frontend-developer.toml")
                .exists(),
            "update must not create a duplicate source-slug file"
        );
    }

    /// A write that overwrites an existing, DIFFERENT file must preserve the old
    /// bytes in the backups dir first; an identical (no-op) write must not.
    #[tokio::test]
    async fn write_backs_up_existing_differing_file() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let dest = home.path().join(".codex/agents/frontend-developer.toml");

        // Simulate a user-edited file already on disk at the dest.
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"USER EDITED CONTENT").unwrap();

        // Update over it (with backups enabled).
        write_agent_files(
            &agent,
            "---\nname: Frontend Developer\n---\nNEW\n",
            "codex",
            home.path(),
            None,
            Some(backups.path()),
            "src-2",
            "body-2",
            "v2",
            "2026-06-06T01:02:03Z",
        )
        .await
        .unwrap();

        // The old bytes were preserved before the overwrite.
        let saved: Vec<_> = std::fs::read_dir(backups.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| std::fs::read(e.path()).unwrap())
            .collect();
        assert_eq!(saved.len(), 1, "exactly one backup created");
        assert_eq!(
            saved[0], b"USER EDITED CONTENT",
            "backup holds the pre-overwrite bytes"
        );

        // A second, byte-identical write makes no new backup (not destructive).
        let before = std::fs::read(&dest).unwrap();
        write_agent_files(
            &agent,
            "---\nname: Frontend Developer\n---\nNEW\n",
            "codex",
            home.path(),
            None,
            Some(backups.path()),
            "src-2",
            "body-2",
            "v2",
            "2026-06-06T02:02:03Z",
        )
        .await
        .unwrap();
        let after = std::fs::read(&dest).unwrap();
        assert_eq!(before, after, "identical render leaves the file unchanged");
        let count = std::fs::read_dir(backups.path()).unwrap().count();
        assert_eq!(count, 1, "no-op write adds no backup");
    }

    #[tokio::test]
    async fn uninstall_canonical_file_needs_no_backup() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\ndescription: Builds UIs.\n---\nBODY\n";
        let dest = home.path().join(".codex/agents/frontend-developer.toml");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, render::render(&agent, raw, "codex").unwrap()).unwrap();

        remove_agent_files(
            &agent,
            raw,
            "codex",
            home.path(),
            None,
            None,
            backups.path(),
            "2026-06-12T00:00:00Z",
        )
        .await
        .unwrap();

        assert!(!dest.exists());
        assert_eq!(std::fs::read_dir(backups.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn uninstall_modified_file_backs_up_before_delete() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\ndescription: Builds UIs.\n---\nBODY\n";
        let dest = home.path().join(".codex/agents/frontend-developer.toml");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"USER MODIFIED").unwrap();

        remove_agent_files(
            &agent,
            raw,
            "codex",
            home.path(),
            None,
            None,
            backups.path(),
            "2026-06-12T00:00:00Z",
        )
        .await
        .unwrap();

        assert!(!dest.exists());
        let saved: Vec<_> = std::fs::read_dir(backups.path())
            .unwrap()
            .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
            .collect();
        assert_eq!(saved, vec![b"USER MODIFIED".to_vec()]);
    }

    #[tokio::test]
    async fn uninstall_missing_file_is_successful() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        remove_agent_files(
            &sample_agent(),
            "---\nname: Frontend Developer\n---\nBODY\n",
            "codex",
            home.path(),
            None,
            None,
            backups.path(),
            "2026-06-12T00:00:00Z",
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn uninstall_copilot_removes_both_destinations() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\n---\nBODY\n";
        for dest in render::dests("copilot", &agent.slug, home.path(), None).unwrap() {
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(dest, raw).unwrap();
        }

        remove_agent_files(
            &agent,
            raw,
            "copilot",
            home.path(),
            None,
            None,
            backups.path(),
            "2026-06-12T00:00:00Z",
        )
        .await
        .unwrap();

        for dest in render::dests("copilot", &agent.slug, home.path(), None).unwrap() {
            assert!(!dest.exists());
        }
    }

    #[tokio::test]
    async fn uninstall_removes_orphaned_skill_dir() {
        // #60: skill-md tools install each agent as `<slug>/SKILL.md`. Uninstall
        // must remove the whole `<slug>/` dir — a leftover empty dir is otherwise
        // re-surfaced by the reconcile scan as an untracked phantom.
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\ndescription: Builds UIs.\n---\nBODY\n";

        for tool in ["antigravity", "osaurus"] {
            let dests = candidate_dests(&agent, raw, tool, home.path(), None).unwrap();
            for dest in &dests {
                std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
                std::fs::write(dest, render::render(&agent, raw, tool).unwrap()).unwrap();
            }

            remove_agent_files(
                &agent,
                raw,
                tool,
                home.path(),
                None,
                None,
                backups.path(),
                "2026-06-12T00:00:00Z",
            )
            .await
            .unwrap();

            for dest in &dests {
                assert!(!dest.exists(), "{tool}: SKILL.md still present at {dest:?}");
                let slug_dir = dest.parent().unwrap();
                assert!(
                    !slug_dir.exists(),
                    "{tool}: orphaned skill dir left at {slug_dir:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn uninstall_backup_failure_preserves_original() {
        let home = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let backup_path = scratch.path().join("not-a-directory");
        std::fs::write(&backup_path, b"occupied").unwrap();
        let agent = sample_agent();
        let raw = "---\nname: Frontend Developer\n---\nBODY\n";
        let dest = home.path().join(".codex/agents/frontend-developer.toml");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"USER MODIFIED").unwrap();

        assert!(remove_agent_files(
            &agent,
            raw,
            "codex",
            home.path(),
            None,
            None,
            &backup_path,
            "2026-06-12T00:00:00Z",
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"USER MODIFIED");
    }

    #[tokio::test]
    async fn uninstall_removal_failure_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("directory");
        std::fs::create_dir(&directory).unwrap();
        assert!(remove_file_strict(&directory).await.is_err());
        assert!(directory.exists());
    }

    #[test]
    fn ledger_json_roundtrips() {
        let recs = vec![InstallRecord {
            slug: "a".into(),
            tool: "cursor".to_string(),
            scope: crate::types::Scope::Project,
            project_path: Some("/p".into()),
            dest: "/p/.cursor/rules/a.mdc".into(),
            source_hash: "sh".into(),
            body_hash: "bh".into(),
            rendered_hash: "rh".into(),
            installed_at: "2026-06-05T00:00:00Z".into(),
            corpus_version: "v".into(),
        }];
        let bytes = serde_json::to_vec(&recs).unwrap();
        // tool serializes camelCase per the wire contract.
        assert!(String::from_utf8_lossy(&bytes).contains("\"cursor\""));
        let back: Vec<InstallRecord> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].tool, "cursor");
    }

    // ---------- Hermes router plugin ----------

    /// A Hermes agent: the corpus filename is `marketing-email-strategist`,
    /// the roster slug (the name slug) is `email-marketing-strategist`.
    fn hermes_agent() -> crate::types::Agent {
        crate::types::Agent {
            slug: "marketing-email-strategist".into(),
            name: "Email Marketing Strategist".into(),
            description: "Runs email campaigns.".into(),
            category: "marketing".into(),
            emoji: Some("📧".into()),
            color: Some("green".into()),
            vibe: Some("Turns lists into revenue.".into()),
            body: String::new(),
        }
    }

    fn hermes_raw() -> &'static str {
        "---\nname: Email Marketing Strategist\ndescription: Runs email campaigns.\ncolor: green\nemoji: 📧\nvibe: Turns lists into revenue.\n---\n# Email Marketing Strategist\n\nYou are an email strategist.\n"
    }

    /// A second agent sharing the same destination — the case the shared-roster
    /// hash model exists for.
    fn hermes_agent_two() -> crate::types::Agent {
        crate::types::Agent {
            slug: "seo-analyst".into(),
            name: "SEO Analyst".into(),
            description: "Analyses search performance.".into(),
            category: "marketing".into(),
            emoji: Some("🔍".into()),
            color: Some("blue".into()),
            vibe: None,
            body: String::new(),
        }
    }

    fn hermes_raw_two() -> &'static str {
        "---\nname: SEO Analyst\ndescription: Analyses search performance.\ncolor: blue\nemoji: 🔍\n---\n# SEO Analyst\n\nYou are an SEO analyst.\n"
    }

    /// The roster path inside a fake home, mirroring the registry's
    /// `dest.user` template for Hermes.
    fn hermes_roster_file(home: &Path) -> PathBuf {
        home.join(".hermes/plugins/agency-agents-router/data/agents.json")
    }

    fn hermes_plugin_dir(home: &Path) -> PathBuf {
        home.join(".hermes/plugins/agency-agents-router")
    }

    async fn read_roster_at(path: &Path) -> Vec<serde_json::Value> {
        let bytes = std::fs::read(path).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The plugin scaffold must be written on first install: manifest, entry
    /// point and the roster. The manifest + entry point are the exact bytes of
    /// the plugin the user already has installed.
    #[tokio::test]
    async fn hermes_install_bootstraps_the_plugin_scaffold() {
        let home = tempfile::tempdir().unwrap();
        write_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();

        let dir = hermes_plugin_dir(home.path());
        assert!(dir.join("plugin.yaml").exists(), "manifest written");
        assert!(dir.join("__init__.py").exists(), "entry point written");
        let roster = hermes_roster_file(home.path());
        assert!(roster.exists(), "roster written");

        // Byte-identical to the scaffold vendored from the installed plugin.
        assert_eq!(
            std::fs::read(dir.join("plugin.yaml")).unwrap(),
            HERMES_PLUGIN_YAML.as_bytes()
        );
        assert_eq!(
            std::fs::read(dir.join("__init__.py")).unwrap(),
            HERMES_PLUGIN_INIT_PY.as_bytes()
        );
    }

    /// An install upserts the agent's entry into the shared roster and the
    /// ledger row points at the roster file (the ONE path every agent in the
    /// tool shares).
    #[tokio::test]
    async fn hermes_install_upserts_an_entry_into_the_shared_roster() {
        let home = tempfile::tempdir().unwrap();
        let rec = write_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();

        let roster_path = hermes_roster_file(home.path());
        // Compare as paths (not raw strings): the registry's dest template uses
        // `/` separators, so the recorded string mixes `/` and the platform's
        // separator — the same shape every other tool's dest has.
        assert_eq!(PathBuf::from(&rec.dest), roster_path);
        let roster = read_roster_at(&roster_path).await;
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0]["slug"], "email-marketing-strategist");
        assert_eq!(roster[0]["division"], "marketing");
        assert_eq!(
            roster[0]["source_path"],
            "marketing/marketing-email-strategist.md"
        );
        // The ledger hash is the hash of THIS entry, not of the whole file.
        assert_eq!(rec.rendered_hash, plugin_entry_hash(&roster[0]));
    }

    /// Re-installing the same agent updates its entry IN PLACE; a second
    /// agent is appended; both entries survive.
    #[tokio::test]
    async fn hermes_install_updates_an_entry_and_keeps_the_others() {
        let home = tempfile::tempdir().unwrap();
        write_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();
        write_agent_files(
            &hermes_agent_two(),
            hermes_raw_two(),
            "hermes",
            home.path(),
            None,
            None,
            "src-2",
            "body-2",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();

        let roster_path = hermes_roster_file(home.path());
        assert_eq!(read_roster_at(&roster_path).await.len(), 2);

        // Re-install agent one with a changed description → its entry is
        // replaced, agent two's entry is untouched, and the order holds.
        let changed = hermes_raw().replace("Runs email campaigns.", "Runs email campaigns (v2).");
        write_agent_files(
            &hermes_agent(),
            &changed,
            "hermes",
            home.path(),
            None,
            None,
            "src-1b",
            "body-1b",
            "v2",
            "2026-12-01T01:00:00Z",
        )
        .await
        .unwrap();

        let after = read_roster_at(&roster_path).await;
        assert_eq!(after.len(), 2, "no duplicate entry");
        assert_eq!(after[0]["slug"], "email-marketing-strategist");
        assert_eq!(after[0]["description"], "Runs email campaigns (v2).");
        assert_eq!(after[1]["slug"], "seo-analyst");
        assert_eq!(after[1]["description"], "Analyses search performance.");
    }

    /// Uninstall removes ONLY this agent's entry; the plugin scaffold stays
    /// (Hermes keeps working with a partial roster).
    #[tokio::test]
    async fn hermes_uninstall_removes_the_entry_and_keeps_the_scaffold() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        write_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();
        write_agent_files(
            &hermes_agent_two(),
            hermes_raw_two(),
            "hermes",
            home.path(),
            None,
            None,
            "src-2",
            "body-2",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();

        remove_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            backups.path(),
            "2026-12-01T02:00:00Z",
        )
        .await
        .unwrap();

        let roster = read_roster_at(&hermes_roster_file(home.path())).await;
        assert_eq!(roster.len(), 1, "only this agent's entry is removed");
        assert_eq!(roster[0]["slug"], "seo-analyst");
        // The scaffold survives so the plugin keeps loading.
        let dir = hermes_plugin_dir(home.path());
        assert!(dir.join("plugin.yaml").exists());
        assert!(dir.join("__init__.py").exists());
    }

    /// Uninstalling the last agent leaves an EMPTY roster, not a deleted
    /// plugin — the plugin stays loadable.
    #[tokio::test]
    async fn hermes_uninstall_of_the_last_agent_leaves_an_empty_roster() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        write_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();

        remove_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            backups.path(),
            "2026-12-01T02:00:00Z",
        )
        .await
        .unwrap();

        let roster = read_roster_at(&hermes_roster_file(home.path())).await;
        assert!(roster.is_empty(), "roster is empty, not deleted");
        assert!(hermes_plugin_dir(home.path()).join("plugin.yaml").exists());
    }

    /// Two agents sharing ONE destination must reconcile independently:
    /// changing one agent's entry leaves the other `Current`.
    #[tokio::test]
    async fn hermes_reconcile_separates_two_agents_sharing_one_dest() {
        let home = tempfile::tempdir().unwrap();
        let rec_a = write_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();
        let rec_b = write_agent_files(
            &hermes_agent_two(),
            hermes_raw_two(),
            "hermes",
            home.path(),
            None,
            None,
            "src-2",
            "body-2",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();
        // Both rows point at the SAME file, but each records its OWN entry's
        // hash — the whole-file hash model cannot be used here.
        assert_eq!(rec_a.dest, rec_b.dest);
        assert_ne!(rec_a.rendered_hash, rec_b.rendered_hash);

        let roster_path = hermes_roster_file(home.path());

        // Both entries reconcile as Current.
        let hash_a = plugin_entry_disk_hash(
            &roster_path,
            "marketing-email-strategist",
            Some("email-marketing-strategist"),
        )
        .await;
        assert_eq!(hash_a.as_deref(), Some(rec_a.rendered_hash.as_str()));
        let hash_b = plugin_entry_disk_hash(&roster_path, "seo-analyst", Some("seo-analyst")).await;
        assert_eq!(hash_b.as_deref(), Some(rec_b.rendered_hash.as_str()));
        assert_eq!(
            classify(
                hash_a.as_deref(),
                &rec_a.rendered_hash,
                &rec_a.source_hash,
                Some(rec_a.source_hash.as_str())
            ),
            InstallState::Current
        );
        assert_eq!(
            classify(
                hash_b.as_deref(),
                &rec_b.rendered_hash,
                &rec_b.source_hash,
                Some(rec_b.source_hash.as_str())
            ),
            InstallState::Current
        );

        // Edit agent A's entry on disk → A is Modified, B stays Current.
        let mut roster = read_roster_at(&roster_path).await;
        roster[0]["description"] = serde_json::Value::String("hand edited".into());
        std::fs::write(&roster_path, serde_json::to_vec_pretty(&roster).unwrap()).unwrap();

        let hash_a2 = plugin_entry_disk_hash(
            &roster_path,
            "marketing-email-strategist",
            Some("email-marketing-strategist"),
        )
        .await;
        let hash_b2 =
            plugin_entry_disk_hash(&roster_path, "seo-analyst", Some("seo-analyst")).await;
        assert_eq!(
            classify(
                hash_a2.as_deref(),
                &rec_a.rendered_hash,
                &rec_a.source_hash,
                Some(rec_a.source_hash.as_str())
            ),
            InstallState::Modified
        );
        assert_eq!(
            classify(
                hash_b2.as_deref(),
                &rec_b.rendered_hash,
                &rec_b.source_hash,
                Some(rec_b.source_hash.as_str())
            ),
            InstallState::Current,
            "a sibling agent's edit must not mark this row modified"
        );

        // Remove agent A's entry → A is Missing (Removed), B still Current.
        let mut roster = read_roster_at(&roster_path).await;
        roster.retain(|e| e["slug"] != "email-marketing-strategist");
        std::fs::write(&roster_path, serde_json::to_vec_pretty(&roster).unwrap()).unwrap();

        let hash_a3 = plugin_entry_disk_hash(
            &roster_path,
            "marketing-email-strategist",
            Some("email-marketing-strategist"),
        )
        .await;
        let hash_b3 =
            plugin_entry_disk_hash(&roster_path, "seo-analyst", Some("seo-analyst")).await;
        assert!(hash_a3.is_none(), "the entry is gone from the roster");
        assert_eq!(
            classify(
                hash_a3.as_deref(),
                &rec_a.rendered_hash,
                &rec_a.source_hash,
                Some(rec_a.source_hash.as_str())
            ),
            InstallState::Removed
        );
        assert_eq!(
            classify(
                hash_b3.as_deref(),
                &rec_b.rendered_hash,
                &rec_b.source_hash,
                Some(rec_b.source_hash.as_str())
            ),
            InstallState::Current
        );
    }

    /// A plugin-kind tool's candidate destination is the single shared roster
    /// file — not a per-agent file.
    #[test]
    fn hermes_candidate_dest_is_the_shared_roster() {
        let home = Path::new("/home/u");
        let dests = candidate_dests(&hermes_agent(), hermes_raw(), "hermes", home, None).unwrap();
        assert_eq!(
            dests,
            vec![PathBuf::from(
                "/home/u/.hermes/plugins/agency-agents-router/data/agents.json"
            )]
        );
    }

    /// The roster file's BYTE format must match what the catalog's own builder
    /// script writes, because the plugin reads it with `json.loads` and the
    /// upstream tooling round-trips it: 2-space indent, a trailing newline,
    /// and raw (not `\uXXXX`-escaped) UTF-8 for emoji.
    #[tokio::test]
    async fn hermes_roster_file_uses_the_upstream_json_format() {
        let home = tempfile::tempdir().unwrap();
        write_agent_files(
            &hermes_agent(),
            hermes_raw(),
            "hermes",
            home.path(),
            None,
            None,
            "src-1",
            "body-1",
            "v1",
            "2026-12-01T00:00:00Z",
        )
        .await
        .unwrap();

        let bytes = std::fs::read(hermes_roster_file(home.path())).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.starts_with("[\n  {\n    \"slug\""), "2-space indent");
        assert!(text.ends_with("\n]\n"), "trailing newline");
        // The emoji is written as raw UTF-8, not an escaped surrogate pair —
        // `json.dumps(..., ensure_ascii=False)` in the upstream builder.
        assert!(
            text.contains('\u{1F4E7}'),
            "emoji must be raw UTF-8, not \\uXXXX-escaped"
        );
        assert!(!text.contains("\\ud83d"), "no escaped surrogates");
        // And it parses back to the same roster.
        let parsed: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["slug"], "email-marketing-strategist");
    }
}
