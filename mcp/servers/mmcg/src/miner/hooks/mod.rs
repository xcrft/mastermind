//! Native client capture, semantic hypotheses and a reviewed bridge to the
//! existing profile. Hooks record observations; they do not grant tool access.

pub mod background;
mod evaluate;
mod fence;
mod influence;
mod install;
mod journal;
mod local;
mod native;
mod profile_context;
mod quality;
pub mod readiness;
mod refiner;
mod semantic;
mod task_mining;
mod worker;

#[cfg(test)]
pub(crate) use install::registration_marker;
pub(crate) use install::{
    hook_command, legacy_registration_marker, program_on_path, LAUNCHER_NAME,
};
pub use refiner::Config as RefinerConfig;

use super::{collection, curation, profile, store};
use crate::bounded_fs::BoundedReadError;
use journal::{Draft, Incoming, Journal};
use serde_json::{json, Value};
use std::io::{IsTerminal, Read};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};

type Error = Box<dyn std::error::Error>;
pub(super) const EXTRACTOR: &str = "persona-hooks-semantic-v1";
// Native tool envelopes can be much larger than retained evidence. Parse a
// bounded envelope, then retain user prose and tool receipts separately.
const MAX_INPUT: u64 = 4 * 1024 * 1024;
const MAX_TEXT: usize = 16 * 1024;
// Another session's delivery in the same project shares this grant's pending
// count and markers. A decision that needs complete capture waits this long
// after the hook started for it to finish, inside install::HOOK_TIMEOUT_SECS.
const DELIVERY_WAIT: Duration = Duration::from_millis(1500);
// All writer lock waits of one delivery end here, measured from the hook start.
// The rest of install::HOOK_TIMEOUT_SECS is for recording a failure as a gap,
// so a busy journal cannot leave a marker without one.
const LOCK_WAIT: Duration = Duration::from_millis(2500);
const GAP_WAIT: Duration = Duration::from_millis(2900);

fn hash(value: &Value) -> String {
    crate::hex::sha256(value.to_string().as_bytes())
}

fn print(value: &Value) -> Result<(), Error> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn client(value: &str) -> Result<(), Error> {
    if !matches!(value, "claude" | "codex") {
        return Err("client must be claude or codex".into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn setup(
    client_id: &str,
    root: &Path,
    write: bool,
    remove: bool,
    profile_client: Option<&str>,
    disable_profile: bool,
    refiner: Option<&RefinerConfig>,
    disable_refiner: bool,
) -> Result<(), Error> {
    print(&setup_report(
        client_id,
        root,
        write,
        remove,
        profile_client,
        disable_profile,
        refiner,
        disable_refiner,
    )?)
}

#[allow(clippy::too_many_arguments)]
pub fn setup_report(
    client_id: &str,
    root: &Path,
    write: bool,
    remove: bool,
    profile_client: Option<&str>,
    disable_profile: bool,
    refiner: Option<&RefinerConfig>,
    disable_refiner: bool,
) -> Result<Value, Error> {
    client(client_id)?;
    let root = root.canonicalize()?;
    if disable_profile && profile_client.is_some() {
        return Err("cannot configure and disable profile delivery together".into());
    }
    if let Some(config) = refiner {
        if remove || disable_refiner {
            return Err("cannot configure and disable a refiner together".into());
        }
        config.validate()?;
    }
    let effective_refiner = if remove || disable_refiner {
        None
    } else if let Some(config) = refiner {
        Some(config.clone())
    } else if journal::path()?.exists() {
        Journal::open(false)?.refiner_config(client_id, &root)?
    } else {
        None
    };
    if let Some(id) = profile_client {
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err("invalid profile client id".into());
        }
    }
    let effective_profile = if remove || disable_profile {
        None
    } else if let Some(reader) = profile_client {
        Some(reader.to_owned())
    } else {
        configured_profile_client(&root, client_id, true)?
    };
    // Revoke first. Installation grants capture only after the native config
    // has been safely written, so a failed install cannot enable collection.
    if write && (remove || disable_refiner) && journal::path()?.exists() {
        let mut db = Journal::open(true)?;
        if remove {
            db.configure(client_id, &root, false, None, false)?;
        }
        db.configure_refiner(client_id, &root, None)?;
    }
    let mut receipt = install::configure(
        client_id,
        &root,
        write,
        remove,
        effective_refiner.as_ref().map(|c| c.timeout_secs),
        effective_profile.is_some(),
    )?;
    if write && !remove {
        let mut db = Journal::open(true)?;
        if disable_profile || profile_client.is_some() {
            db.configure_profile_delivery(client_id, &root, disable_profile)?;
        }
        let grant = db.configure(client_id, &root, true, effective_profile.as_deref(), false)?;
        if refiner.is_some() || disable_refiner {
            db.configure_refiner(client_id, &root, effective_refiner.as_ref())?;
        }
        receipt["capture_grant"] = serde_json::to_value(grant)?;
    }
    receipt["refiner"] = refiner_status(effective_refiner.as_ref());
    receipt["readiness"] = readiness::report(client_id, &root)?;
    receipt["profile_delivery"] = json!({"client_id":effective_profile,"requires_existing_read_grant":true,
        "trigger":"UserPromptSubmit","selection":"task_paths_role_and_workflow","requires_refiner":false,
        "note":"Each event retains prior context exposure. Dependent observations can be inspected but cannot count as unexposed habit support."});
    receipt["next"]=json!("Restart a client session after setup. With profile delivery enabled, Stop collects local explicit-statement candidates. Semantic analysis selects a processor explicitly. User-channel citations require authorship attestation and habit review.");
    Ok(receipt)
}

/// Reuse the configured audience, or an already granted native client. This
/// never creates a store or grants a new reader access.
/// `convert` is passed to [`crate::onboarding::profile_access`]: automatic
/// task paths convert an older store, read-only diagnostics do not.
pub fn configured_profile_client(
    root: &Path,
    client_id: &str,
    convert: bool,
) -> Result<Option<String>, Error> {
    client(client_id)?;
    let root = root.canonicalize()?;
    if crate::onboarding::load(&root)?.is_some_and(|settings| {
        !settings.profile_access || !settings.clients.iter().any(|client| client == client_id)
    }) {
        return Ok(None);
    }
    if journal::path()?.exists() {
        let db = Journal::open(false)?;
        if db.profile_delivery_disabled(client_id, &root)? {
            return Ok(None);
        }
        if let Some(grant) = db.grant(client_id, &root)? {
            if grant.enabled && grant.profile_client.is_some() {
                return Ok(grant.profile_client);
            }
        }
    }
    Ok(crate::onboarding::profile_access(&root, client_id, convert)?.then(|| client_id.to_owned()))
}

/// Completion records this optional local refresh independently from its
/// correctness verdict. A failed persona refresh cannot approve or fail a task.
pub fn refresh_task_profile(root: &Path, selected: Option<&str>) -> Option<Value> {
    drain_local_for_task(root);
    let reader = selected.map(str::to_owned).or_else(|| {
        ["claude", "codex"]
            .into_iter()
            .find_map(|client| configured_profile_client(root, client, true).ok().flatten())
    })?;
    Some(profile::refresh_for_task(root, &reader).unwrap_or_else(
        |_| json!({"status":"failed","reason":"local_profile_refresh_unavailable","model":false}),
    ))
}

/// Each task boundary retries bounded durable local work. No worker or model is started.
pub fn drain_local_for_task(root: &Path) {
    let result = (|| -> Result<(), Error> {
        if !journal::path()?.exists() {
            return Ok(());
        }
        let mut db = Journal::open(true)?;
        for client in ["claude", "codex"] {
            if let Some(grant) = db.grant(client, root)? {
                if task_mining::drain(&mut db, &grant).is_err() {
                    eprintln!("Mastermind: local task finalizer remains pending");
                }
                local::drain(&mut db, &grant)?;
            }
        }
        Ok(())
    })();
    if result.is_err() {
        eprintln!("Mastermind: local candidate retry remains pending");
    }
}

pub fn status(client_id: &str, root: &Path) -> Result<(), Error> {
    client(client_id)?;
    let root = root.canonicalize()?;
    let observed = readiness::report(client_id, &root)?;
    // A refused marker directory is not an unavailable journal. Report each
    // with its own reason.
    let fence = fence::pending(client_id, &root);
    let legacy = (|| -> Result<Value, Error> {
        match std::fs::symlink_metadata(journal::path()?) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({"status":"not_configured"}));
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let db = Journal::open(false)?;
        let config = db.refiner_config(client_id, &root)?;
        Ok(
            json!({"grant":db.grant(client_id,&root)?,"capture_pending":fence.as_ref().ok(),
        "capture_fence_error":fence.as_ref().err().map(ToString::to_string),"journal":journal::path()?,
        "coverage":"Native hook events only; no hidden reasoning, complete transcript or universal tool mediation.",
        "protection":"capture_only","source_attribution":"user_channel_requires_attestation",
        "refiner":refiner_status(config.as_ref())}),
        )
    })();
    let mut packet = legacy
        .unwrap_or_else(|_| json!({"status":"unavailable","reason":"capture_journal_unavailable"}));
    packet["readiness"] = observed;
    print(&packet)
}

fn refiner_status(config: Option<&RefinerConfig>) -> Value {
    match config {
        Some(config) => {
            json!({"status":"configured","provider":config.provider,"processor":config.processor,
            "timeout_seconds":config.timeout_secs,"native_delivery":"additional_context","execution_permission":false})
        }
        None => json!({"status":"not_configured","reason":"select_refiner_processor_or_provider"}),
    }
}

pub fn intake(id: &str) -> Result<(), Error> {
    check_id(id)?;
    print(&serde_json::to_value(Journal::open(false)?.intake(id)?)?)
}

pub fn evaluate_refiner(input: &Path, config: &RefinerConfig) -> Result<(), Error> {
    print(&evaluate::evaluate(input, config)?)
}

pub fn bind_task(id: &str, spec: &Path, root: &Path, expected: Option<&str>) -> Result<(), Error> {
    check_id(id)?;
    if let Some(revision) = expected {
        check_id(revision)?;
    }
    print(&journal::task::bind(id, spec, root, expected)?)
}

pub(crate) fn task_intake(root: &Path, spec: &Path) -> Result<Option<(String, Value)>, String> {
    journal::task::load(root, spec).map_err(|error| error.to_string())
}

pub(crate) fn review_queue(root: &Path, audience: &str) -> Value {
    let result = (|| -> Result<Value, Error> {
        if !super::access::valid_client_id(audience) {
            return Err("invalid audience".into());
        }
        let root = root.canonicalize()?;
        let path = store::ProfileStore::db_path().ok_or("profile store is unavailable")?;
        let profile = store::ProfileStore::open_optional_read_only(&path)?
            .ok_or("profile access is absent")?;
        let allowed = || {
            profile
                .reader_allowed(root.to_str().ok_or("invalid project root")?, audience)
                .map_err(Error::from)
        };
        if !allowed()? {
            return Err("profile access denied".into());
        }
        let queue = if journal::path()?.exists() {
            Journal::open(false)?.review_queue(&root)?
        } else {
            json!({"status":"not_configured","total":null,"returned":0,"truncated":false,"items":[]})
        };
        if !allowed()? {
            return Err("profile access revoked".into());
        }
        Ok(queue)
    })();
    result.unwrap_or_else(
        |_| json!({"status":"unavailable","total":null,"returned":0,"truncated":false,"items":[]}),
    )
}

pub fn recover(client_id: &str, root: &Path) -> Result<(), Error> {
    client(client_id)?;
    // A deleted or renamed project keeps its grant and markers. Its stored
    // canonical root is accepted as given; any other path finds no grant.
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => root.to_path_buf(),
        Err(error) => return Err(error.into()),
    };
    let grant = Journal::open(true)?.recover(client_id, &root)?;
    print(
        &json!({"grant":grant,"note":"A new capture generation invalidates earlier evidence. Restart the client session; this does not declare a missing event recovered."}),
    )
}

pub fn receive(client_id: &str, root: &Path) -> Result<(), Error> {
    let started = Instant::now();
    client(client_id)?;
    // Controller prompts contain generated instructions and may include mined
    // preferences. Inherited native hooks must not turn that input into new
    // user-channel evidence. Refuse before opening any journal or capture fence.
    if std::env::var_os("MMCG_INPUT_ORIGIN").as_deref() == Some(std::ffi::OsStr::new("controller"))
    {
        eprintln!(
            "{}",
            json!({"status":"skipped","reason":"controller_generated_input"})
        );
        return print(&json!({}));
    }
    if std::env::var_os("MASTERMIND_MINER").is_some() || !journal::path()?.exists() {
        return print(&json!({}));
    }
    let root = install::owning_project(client_id, &root.canonicalize()?);
    // The marker exists before the journal is opened. If opening or
    // begin_capture fails (a busy journal), or the process is killed, the
    // marker stays without a journal gap; status reports such markers.
    let delivery = fence::begin(client_id, &root)?;
    let mut db = Journal::open(true)?;
    db.wait_until(started + LOCK_WAIT)?;
    let Some(grant) = db.begin_capture(client_id, &root)? else {
        delivery.clear()?;
        return print(&json!({}));
    };
    // A failure in deliver records one durable gap and keeps its marker until
    // recovery. Later events then clear their own marker at once, so a
    // persistent journal failure cannot exhaust the fence directory.
    let delivered = match deliver(&mut db, &grant, &delivery, client_id, &root, started) {
        Ok(delivered) => delivered,
        Err(failure) => {
            db.wait_until(started + GAP_WAIT)?;
            db.finish_ignored(&grant, failure.gap)?;
            return Err(failure.message.into());
        }
    };
    let Some(Delivered {
        value,
        receipt,
        kind,
        native_session,
    }) = delivered
    else {
        db.wait_until(started + GAP_WAIT)?;
        db.finish_ignored(&grant, None)?;
        delivery.clear()?;
        return print(&json!({}));
    };
    delivery.clear()?;
    // Capture is committed. Optional follow-up work keeps the same budget.
    db.wait_until(started + LOCK_WAIT)?;
    if kind == "SessionStart" && receipt["status"] == "recorded" {
        if let Err(error) = background::on_session_start(client_id, &root, &native_session) {
            // Capture has already committed. A failed optional worker start
            // cannot turn the native event into missing personal evidence.
            eprintln!(
                "{}",
                json!({"status":"degraded","component":"native_mining_start","reason":error.to_string()})
            );
        }
    }
    if kind == "Stop"
        && receipt["continuation"].is_null()
        && matches!(receipt["status"].as_str(), Some("recorded" | "duplicate"))
    {
        if let Some(episode) = receipt["episode"].as_str() {
            local::automatic(&mut db, &grant, episode);
            if receipt["status"] == "recorded" {
                task_mining::on_stop(&mut db, &grant, episode);
                if let Err(error) =
                    background::on_episode_closed(client_id, &root, &native_session, episode)
                {
                    eprintln!(
                        "{}",
                        json!({"status":"degraded","component":"native_mining_resume","reason":error.to_string()})
                    );
                }
            }
        }
    }
    if let Some(episode) = receipt["revised_episode"].as_str() {
        local::automatic(&mut db, &grant, episode);
        if kind != "Stop" {
            task_mining::on_source_update(&mut db, &grant, episode);
        }
    }
    if task_mining::drain(&mut db, &grant).is_err() {
        eprintln!("Mastermind: local task finalizer remains pending");
    }
    if local::drain(&mut db, &grant).is_err() {
        eprintln!("Mastermind: local candidate retry remains pending");
    }
    let mut contexts = Vec::new();
    if kind == "UserPromptSubmit"
        && receipt["status"] == "recorded"
        && receipt["continuation_prompt"] != true
    {
        if let Some(episode) = receipt["episode"].as_str() {
            match task_mining::context(&mut db, &grant, episode) {
                Ok(Some(context)) => contexts.push(context),
                Ok(None) => {}
                Err(_) => eprintln!("Mastermind: task mining context withheld"),
            }
        }
        if let (Some(episode), Some(event_id), Some(original)) = (
            receipt["episode"].as_str(),
            receipt["event_id"].as_str(),
            value["prompt"].as_str(),
        ) {
            if let Some((config, mut intake)) =
                db.begin_intake(&grant, episode, event_id, original, started + DELIVERY_WAIT)?
            {
                if intake.status == "pending" {
                    let processing = Instant::now();
                    let _cancel = worker::Cancellation::install()?;
                    let result = refiner::process(&intake.input, &config);
                    // Another delivery gets the same short wait after
                    // processing, within the refiner timeout this hook's
                    // client allows on top of the ordinary budget.
                    let deadline = (Instant::now() + DELIVERY_WAIT)
                        .min(started + Duration::from_secs(config.timeout_secs) + DELIVERY_WAIT);
                    // The refiner extends this hook's client timeout by its own.
                    db.wait_until(started + Duration::from_secs(config.timeout_secs) + LOCK_WAIT)?;
                    intake = db.finish_intake(
                        &grant,
                        &intake,
                        result,
                        processing.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                        deadline,
                    )?;
                }
                if intake.status == "offered" {
                    contexts.push(refiner::context(
                        &intake.input,
                        intake
                            .response
                            .as_ref()
                            .ok_or("offered intake has no response")?,
                        contexts.iter().map(String::len).sum::<usize>() + 2 * contexts.len(),
                    )?);
                } else if intake.status == "degraded" {
                    contexts.push(format!("Mastermind refiner status (advisory metadata): {}. The original request remains authoritative. No workflow handoff was produced.",
                        json!({"intake_id":intake.input.id,"status":intake.status,"reason":intake.reason})));
                }
            }
        }
        if let (Some(reader), Some(episode)) =
            (grant.profile_client.as_deref(), receipt["episode"].as_str())
        {
            let used = contexts.iter().map(String::len).sum::<usize>() + 2 * contexts.len();
            match profile_context::deliver(&mut db, &grant, episode, reader, &root, used) {
                Ok(Some(context)) => contexts.push(context),
                Ok(None) => {}
                Err(_) => eprintln!(
                    "{}",
                    json!({"profile_delivery":"omitted","reason":"profile_or_capture_unavailable"})
                ),
            }
        }
    }
    // Successful native output is intentionally only the client hook protocol.
    // A receipt on stdout would be injected into some clients' model context.
    let output = if !receipt["continuation"].is_null() {
        receipt["continuation"].clone()
    } else if contexts.is_empty() {
        json!({})
    } else {
        json!({"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":contexts.join("\n\n")}})
    };
    print(&output)
}

struct Delivered {
    value: Value,
    receipt: Value,
    kind: String,
    native_session: String,
}

struct DeliveryFailure {
    // None for a revoked delivery: recovery has just cleared this grant, and a
    // delivery that lost its marker to it must not stop the new generation.
    gap: Option<&'static str>,
    message: String,
}

impl<E: Into<Error>> From<E> for DeliveryFailure {
    fn from(error: E) -> Self {
        let error = error.into();
        // A full journal needs space freed before recovery, unlike other
        // delivery failures, so status names it separately.
        let full = error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            == Some(rusqlite::ErrorCode::DiskFull);
        Self {
            gap: Some(if full {
                "journal_full"
            } else {
                "capture_delivery_failed"
            }),
            message: error.to_string(),
        }
    }
}

fn deliver(
    db: &mut Journal,
    grant: &journal::Grant,
    delivery: &fence::Fence,
    client_id: &str,
    root: &Path,
    started: Instant,
) -> Result<Option<Delivered>, DeliveryFailure> {
    if !delivery.current()? {
        return Err(DeliveryFailure {
            gap: None,
            message: "capture was revoked during delivery admission".into(),
        });
    }
    // The committed pending fence survives EOF errors, size violations,
    // client timeouts, crashes and failures to append the observation.
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut bytes)?;
    let parsed = if bytes.len() as u64 > MAX_INPUT {
        Err("hook input exceeded 4 MiB".to_owned())
    } else {
        crate::setup::parse_json_unique(&bytes)
    };
    let value = match parsed {
        Ok(value) => value,
        Err(_) => {
            return Err(DeliveryFailure {
                gap: Some("invalid_or_oversized_hook_input"),
                message: "hook input invalid; capture has a coverage gap, inspect hooks status"
                    .into(),
            });
        }
    };
    let native_cwd = value
        .get("cwd")
        .and_then(Value::as_str)
        .and_then(|p| Path::new(p).canonicalize().ok());
    let Some(native_cwd) = native_cwd else {
        return Err(DeliveryFailure {
            gap: Some("missing_or_unavailable_cwd"),
            message: "hook cwd unavailable; capture has a coverage gap".into(),
        });
    };
    let project = profile::persona_project_id(root).ok_or("cannot resolve project identity")?;
    if !native_cwd.starts_with(root)
        || profile::persona_project_id(&native_cwd).as_deref() != Some(project.as_str())
    {
        return Ok(None);
    }
    let mut incoming = match normalize(&value) {
        Ok(event) => event,
        Err(_) => {
            return Err(DeliveryFailure {
                gap: Some("unsupported_hook_schema"),
                message: "unsupported hook schema; capture has a coverage gap".into(),
            });
        }
    };
    if incoming.model.is_none() && client_id == "claude" && incoming.kind == "Stop" {
        // Missing or unsafe model metadata must not prevent local capture.
        match native::transcript_model(&value, root) {
            Ok(Some((model, binding))) => {
                incoming.model = Some(model);
                incoming.model_binding = Some(binding);
            }
            Ok(None) => {}
            Err(_) => eprintln!(
                "{}",
                json!({"model_capture":"omitted","reason":"native_transcript_unavailable"})
            ),
        }
        if incoming.model.is_none() {
            incoming.model_binding = native::pending_transcript_binding(&value);
        }
    }
    if incoming.kind == "UserPromptSubmit"
        && std::env::var_os("MMCG_INPUT_ORIGIN").as_deref()
            == Some(std::ffi::OsStr::new("automation"))
    {
        incoming.origin = "automation_or_agent".into();
        incoming.digest = hash(&json!([incoming.digest, "native_automation_origin_v1"]));
    }
    let kind = incoming.kind.clone();
    let native_session = incoming.native_session.clone();
    let repository = profile::persona_repository_id(root).unwrap_or_default();
    if kind == "Stop" {
        // The task mining decision under the writer lock needs this delivery
        // to be the only one admitted, and checks that itself. A failed or
        // timed out wait only means that decision fails closed.
        let _ = db.await_other_deliveries(grant, 1, started + DELIVERY_WAIT);
    }
    if !delivery.current()? {
        return Err(DeliveryFailure {
            gap: None,
            message: "capture was revoked during delivery".into(),
        });
    }
    db.wait_until(started + LOCK_WAIT)?;
    let receipt = db.receive(grant, incoming, &project, &repository)?;
    Ok(Some(Delivered {
        value,
        receipt,
        kind,
        native_session,
    }))
}

pub fn submit_task_mining(
    root: &Path,
    client_id: &str,
    ticket: &str,
    candidates: &Value,
) -> Result<Value, Error> {
    client(client_id)?;
    let root = root.canonicalize()?;
    Journal::open(true)?.submit_task_mining(&root, client_id, ticket, candidates)
}

pub fn finish_task_mining(episode: &str) -> Result<(), Error> {
    task_mining::finish(episode)
}

fn identifier<'a>(v: &'a Value, name: &str) -> Result<&'a str, Error> {
    let value = v
        .get(name)
        .and_then(Value::as_str)
        .ok_or("missing hook identifier")?;
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err("invalid hook identifier".into());
    }
    Ok(value)
}

fn normalize(v: &Value) -> Result<Incoming, Error> {
    let session = identifier(v, "session_id")?;
    let kind = identifier(v, "hook_event_name")?;
    let supported = [
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
        "PostToolUseFailure",
        "Stop",
        "SessionEnd",
        "PreCompact",
        "SubagentStart",
        "SubagentStop",
        "Interrupt",
        "StopFailure",
        "PostModelSwitch",
    ];
    if !supported.contains(&kind) {
        return Err("unsupported hook event".into());
    }
    let stop_hook_active = match v.get("stop_hook_active") {
        None => false,
        Some(Value::Bool(active)) => *active,
        _ => return Err("invalid stop hook state".into()),
    };
    let turn = ["turn_id", "prompt_id"]
        .into_iter()
        .find(|key| v.get(*key).is_some_and(|value| !value.is_null()))
        .map(|key| identifier(v, key))
        .transpose()?
        .map(str::to_owned);
    let tool = v
        .get("tool_use_id")
        .filter(|value| !value.is_null())
        .map(|_| identifier(v, "tool_use_id"))
        .transpose()?
        .map(str::to_owned);
    let native_key = if v.get("event_id").is_some() {
        Some(format!("{kind}:event:{}", identifier(v, "event_id")?))
    } else if let Some(tool) = &tool {
        Some(format!("{kind}:tool:{tool}"))
    } else if matches!(kind, "UserPromptSubmit" | "Stop") {
        turn.as_ref().map(|id| {
            if kind == "Stop" && stop_hook_active {
                format!("{kind}:continued:turn:{id}")
            } else {
                format!("{kind}:turn:{id}")
            }
        })
    } else {
        None
    };
    let digest = hash(v);
    let (actor, mut origin, mut text) = match kind {
        "UserPromptSubmit" => (
            "user",
            "user_channel_unverified",
            v.get("prompt")
                .and_then(Value::as_str)
                .ok_or("missing prompt")?
                .to_owned(),
        ),
        "Stop" | "SubagentStop" => (
            "assistant",
            "agent",
            v.get("last_assistant_message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
        "PreToolUse" => ("assistant", "agent", tool_receipt(v, &digest)?),
        "PostToolUse" | "PostToolUseFailure" => ("tool", "tool", tool_receipt(v, &digest)?),
        _ => ("system", "client", String::new()),
    };
    if kind == "UserPromptSubmit"
        && (task_mining::is_instruction(&text)
            || [
                "agent_id",
                "parent_session_id",
                "parent_thread_id",
                "forked_from_id",
            ]
            .iter()
            .any(|key| v.get(key).is_some_and(|v| !v.is_null()))
            || v.get("is_automated").and_then(Value::as_bool) == Some(true)
            || v.get("prompt_origin")
                .and_then(Value::as_str)
                .is_some_and(|s| s != "human"))
    {
        origin = "automation_or_agent";
    }
    let mut gap = None;
    if text.len() > MAX_TEXT {
        text.clear();
        gap = Some("oversized_event_content".into());
    } else if semantic::secret_like(&text) {
        text.clear();
        gap = Some("redacted_event_content".into());
    }
    let forked = ["parent_session_id", "parent_thread_id", "forked_from_id"]
        .iter()
        .any(|key| v.get(key).is_some_and(|v| !v.is_null()));
    let tool_name = v.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let tool_input = v
        .get("tool_input")
        .map(Value::to_string)
        .unwrap_or_default();
    let profile_read = matches!(kind, "PreToolUse" | "PostToolUse" | "PostToolUseFailure")
        && (tool_name.ends_with("mmcg_profile")
            || tool_name.ends_with("mmcg_context")
            || (matches!(tool_name, "Read" | "Bash" | "read_file" | "exec_command")
                && (tool_input.contains("style.md")
                    || tool_input.contains("mmcg context")
                    || tool_input.contains("mastermind context"))));
    let profile_exposure = profile_read.then(|| {
        json!({"status":"possible_tool_exposure","tool":retained_tool_name(v),
        "native_event_digest":digest,"profile_revision":"unknown"})
    });
    let model = native::hook_model(v, kind)?;
    Ok(Incoming {
        model_binding: model.as_ref().map(|_| json!({"source":"native_hook"})),
        model,
        native_session: session.into(),
        native_turn: turn,
        native_key,
        digest,
        kind: kind.into(),
        actor: actor.into(),
        origin: origin.into(),
        text,
        tool_id: tool,
        gap,
        forked,
        fresh_start: kind == "SessionStart"
            && v.get("source").and_then(Value::as_str) == Some("startup")
            && !forked,
        profile_exposure,
        stop_hook_active,
    })
}

fn retained_tool_name(value: &Value) -> Option<&str> {
    value["tool_name"].as_str().filter(|name| {
        name.len() <= 128
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
            && !semantic::secret_like(name)
    })
}

fn tool_receipt(value: &Value, digest: &str) -> Result<String, Error> {
    // Tool bodies are not personal evidence. Retain their identities without
    // copying arbitrary output or credentials into the persona journal.
    Ok(serde_json::to_string(&json!({"capture":"metadata_only",
        "tool_name":retained_tool_name(value),"native_event_digest":digest,
        "native_event_bytes":serde_json::to_vec(value)?.len()}))?)
}

pub fn episodes(root: &Path, limit: usize, after: Option<&str>) -> Result<(), Error> {
    let root = root.canonicalize()?;
    if !journal::path()?.exists() {
        return print(&json!({"episodes":[]}));
    }
    let list = Journal::open(false)?.list(&root, limit + 1, after.unwrap_or(""))?;
    let next = if list.len() > limit {
        list.get(limit - 1).and_then(|e| e["id"].as_str())
    } else {
        None
    };
    print(&json!({"episodes":list.iter().take(limit).collect::<Vec<_>>(),"next_after":next}))
}

pub fn show(episode: &str) -> Result<(), Error> {
    check_id(episode)?;
    let db = Journal::open(false)?;
    print(
        &json!({"episode":db.snapshot(episode)?,"capture":db.episode(episode)?,"drafts":db.draft_receipts(episode)?,"intake":db.intake_for_episode(episode)?,"task_mining":db.task_mining_receipt(episode)?,"analyses":db.analysis_receipts(episode)?,
        "note":"User-channel text is unverified authorship. Stop is an observed boundary, not task completion. Tool receipts retain identities and digests, not bodies or proof of success. ToolTrace binds receipts omitted from the bounded context."}),
    )
}

pub fn mine_local(root: &Path, limit: usize, after: &str) -> Result<(), Error> {
    let root = root.canonicalize()?;
    drain_local_for_task(&root);
    print(&local::mine(&root, limit, after)?)
}

pub fn archive(root: &Path, limit: usize) -> Result<(), Error> {
    let root = root.canonicalize()?;
    let mut db = Journal::open(true)?;
    let archived = db.compact(Some(&root), limit)?;
    print(&json!({"archived":archived,"retention":db.retention()?,"source_preserved":true}))
}

pub fn evaluate_local(path: &Path) -> Result<(), Error> {
    print(&quality::run(path)?)
}

pub fn analyze(
    episode: &str,
    revision: &str,
    processor: Option<&Path>,
    provider: Option<&str>,
    args: &[String],
    timeout: u64,
) -> Result<(), Error> {
    check_id(episode)?;
    check_id(revision)?;
    let input = Journal::open(false)?.snapshot(episode)?;
    if input.revision != revision {
        return Err("episode revision changed; inspect again".into());
    }
    let processor_receipt = processor_receipt(&input, processor, provider, args)?;
    let drafts = match (processor, provider) {
        (Some(processor), None) => semantic::analyze(&input, processor, args, timeout)?,
        (None, Some(provider)) if args.is_empty() => native::analyze(&input, provider, timeout)?,
        _ => {
            return Err(
                "select either --processor with arguments or --provider native, claude or codex"
                    .into(),
            )
        }
    };
    if processor_receipt != self::processor_receipt(&input, processor, provider, args)? {
        return Err("semantic processor changed during analysis".into());
    }
    let mut db = Journal::open(true)?;
    let current = db.snapshot(episode)?;
    if current.revision != revision || !current.coverage_gaps.is_empty() {
        return Err("episode changed or capture became incomplete during analysis".into());
    }
    print(
        &json!({"drafts":db.store_drafts(&input,&drafts,processor_receipt)?,
        "note":"Unreviewed semantic hypotheses. Inspect exact citations and attest authorship before proposing a habit; no draft is active in LLM context."}),
    )
}

/// An explicitly invoked worker, separate from the latency-sensitive hook.
/// Completed checkpoints include empty results. Short leases avoid duplicate
/// provider requests from simultaneous workers for one episode revision.
pub fn mine(
    root: &Path,
    processor: Option<&Path>,
    provider: Option<&str>,
    args: &[String],
    timeout: u64,
    limit: usize,
    after: Option<&str>,
) -> Result<(), Error> {
    let report = mine_page(root, processor, provider, args, timeout, limit, after)?;
    print(&report)?;
    if report["failed"] == true {
        return Err(
            "semantic worker stopped after a processor failure; the failed episode can be retried"
                .into(),
        );
    }
    Ok(())
}

/// Watch the local journal in one explicitly started foreground process.
/// A separate read connection makes data_version meaningful across batches.
pub fn follow(
    root: &Path,
    processor: Option<&Path>,
    provider: Option<&str>,
    args: &[String],
    timeout: u64,
    limit: usize,
) -> Result<(), Error> {
    use std::time::{Duration, Instant};

    let root = root.canonicalize()?;
    let _cancellation = worker::Cancellation::install()?;
    let observer = Journal::open(false)?;
    let mut last_version = None;
    let mut last_pass = Instant::now();
    print(
        &json!({"status":"following","project_root":root,"note":"New eligible episodes are sent to the selected processor while this foreground worker runs. Ctrl-C stops it. Drafts require review."}),
    )?;
    while !worker::interrupted() {
        let version = observer.data_version()?;
        // A periodic pass also retries expired leases left by crashed workers.
        if last_version != Some(version) || last_pass.elapsed() >= Duration::from_secs(30) {
            let mut after = None;
            let mut model_pending = false;
            loop {
                let report = mine_page(
                    &root,
                    processor,
                    provider,
                    args,
                    timeout,
                    limit,
                    after.as_deref(),
                )?;
                model_pending |= report["model_pending"] == true;
                if worker::interrupted() {
                    break;
                }
                if report["results"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty())
                {
                    print(&report)?;
                }
                if report["failed"] == true {
                    return Err(
                        "semantic worker stopped after a processor failure; restart to retry"
                            .into(),
                    );
                }
                after = report["next_after"].as_str().map(str::to_owned);
                if after.is_none() {
                    break;
                }
            }
            last_version = (!model_pending).then_some(version);
            last_pass = Instant::now();
        }
        for _ in 0..20 {
            if worker::interrupted() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    print(&json!({"status":"stopped"}))
}

fn mine_page(
    root: &Path,
    processor: Option<&Path>,
    provider: Option<&str>,
    args: &[String],
    timeout: u64,
    limit: usize,
    after: Option<&str>,
) -> Result<Value, Error> {
    mine_page_controlled(root, processor, provider, args, timeout, limit, after, None)
}

#[allow(clippy::too_many_arguments)]
fn mine_page_controlled(
    root: &Path,
    processor: Option<&Path>,
    provider: Option<&str>,
    args: &[String],
    timeout: u64,
    limit: usize,
    after: Option<&str>,
    mut control: Option<&mut background::Runtime>,
) -> Result<Value, Error> {
    let root = root.canonicalize()?;
    if let Some(after) = after {
        check_id(after)?;
    }
    if !journal::path()?.exists() {
        return Ok(json!({"results":[],"next_after":null,"failed":false}));
    }
    let mut db = Journal::open(true)?;
    let rows = db.list(&root, 33, after.unwrap_or(""))?;
    let mut results = vec![];
    let mut skipped = vec![];
    let mut next = None;
    let mut visited = 0;
    let mut attempts = 0;
    let mut failure = false;
    let mut model_pending = false;
    for row in rows.iter().take(32) {
        if worker::interrupted() || attempts >= limit {
            break;
        }
        let id = row["id"].as_str().ok_or("episode id unavailable")?;
        next = Some(id.to_owned());
        visited += 1;
        let mut input = db.snapshot(id)?;
        if control
            .as_ref()
            .is_some_and(|control| control.client() != input.client)
        {
            continue;
        }
        if !input.coverage_gaps.is_empty() {
            skipped.push(json!({"episode":id,"reason":"incomplete"}));
            continue;
        }
        if processor.is_none() && input.model.is_none() {
            if let Ok(Some((model, binding))) = native::pending_model(&input) {
                if db.bind_model(&input, model, binding)? {
                    input = db.snapshot(id)?;
                    if let Some(grant) = db.grant(&input.client, &root)? {
                        local::automatic(&mut db, &grant, id);
                        let _ = local::drain(&mut db, &grant);
                    }
                }
            }
        }
        if processor.is_none() && input.model.is_none() {
            model_pending |= input
                .model_binding
                .as_ref()
                .is_some_and(|binding| binding["source"] == "native_session_transcript_pending");
            skipped.push(json!({"episode":id,"reason":"native_model_not_captured"}));
            continue;
        }
        if !input.coverage_gaps.is_empty() {
            skipped.push(json!({"episode":id,"reason":"incomplete"}));
            continue;
        }
        let processor_receipt = match processor_receipt(&input, processor, provider, args) {
            Err(error)
                if worker::interrupted()
                    && matches!(
                        error.downcast_ref::<BoundedReadError>(),
                        Some(BoundedReadError::Interrupted)
                    ) =>
            {
                break;
            }
            result => result?,
        };
        let Some(lease) = db.claim_analysis(id, &input.revision, &processor_receipt, timeout)?
        else {
            skipped.push(json!({"episode":id,"reason":"completed_or_leased_or_changed"}));
            continue;
        };
        attempts += 1;
        let result = (|| -> Result<Vec<journal::Draft>, Error> {
            if let Some(control) = control.as_mut() {
                control.before_attempt()?;
            }
            let drafts = match (processor, provider) {
                (Some(processor), None) => semantic::analyze(&input, processor, args, timeout)?,
                (None, Some(provider)) if args.is_empty() => {
                    native::analyze(&input, provider, timeout)?
                }
                _ => {
                    return Err(
                        "select either --processor with arguments or --provider native, claude or codex".into(),
                    )
                }
            };
            let current = db.snapshot(id)?;
            if current.revision != input.revision || !current.coverage_gaps.is_empty() {
                return Err("episode changed during analysis".into());
            }
            if processor_receipt != self::processor_receipt(&input, processor, provider, args)? {
                return Err("semantic processor changed during analysis".into());
            }
            if let Some(control) = control.as_mut() {
                control.before_publish()?;
            }
            db.store_drafts(&input, &drafts, processor_receipt.clone())
        })();
        match result {
            Ok(drafts) => {
                results.push(json!({"episode":id,"revision":input.revision,"drafts":drafts}))
            }
            Err(error) => {
                db.analysis_failed(id, &input.revision, &processor_receipt, lease)?;
                if worker::interrupted() {
                    break;
                }
                if db.snapshot(id).is_ok_and(|current| {
                    current.revision != input.revision || !current.coverage_gaps.is_empty()
                }) {
                    // A new turn can supersede a draft while a provider runs.
                    // Retry its new revision on the next pass without forcing
                    // the user to restart a healthy continuous worker.
                    skipped.push(json!({"episode":id,"reason":"changed_during_analysis"}));
                    continue;
                }
                results.push(json!({"episode":id,"error":error.to_string()}));
                failure = true;
                break;
            }
        }
    }
    let next = if visited < rows.len() { next } else { None };
    Ok(
        json!({"results":results,"skipped":skipped,"next_after":next,"failed":failure,"model_pending":model_pending,
        "note":"Only unreviewed hypotheses are stored. No provider requests are scheduled after this worker exits."}),
    )
}

fn processor_receipt(
    input: &semantic::EpisodeInput,
    processor: Option<&Path>,
    provider: Option<&str>,
    args: &[String],
) -> Result<Value, Error> {
    let selected = provider
        .map(|provider| native::provider(provider, &input.client))
        .transpose()?;
    let mut receipt = background::processor_fingerprint(
        Path::new(&input.project_root),
        processor,
        selected,
        args,
    )?;
    if selected.is_some() {
        receipt["native_adapter"] = json!(native::VERSION);
        receipt["model"] = json!(input.model);
        receipt["model_source"] = input
            .model_binding
            .as_ref()
            .and_then(|binding| binding.get("source"))
            .cloned()
            .unwrap_or(json!("native_hook"));
        receipt["model_binding"] = json!(input.model_binding);
        receipt["source_client"] = json!(input.client);
    }
    Ok(receipt)
}

pub fn draft(id: &str) -> Result<(), Error> {
    check_id(id)?;
    let db = Journal::open(false)?;
    let draft = db.draft(id)?;
    let snapshot = db.snapshot(&draft.episode)?;
    print(
        &json!({"draft":draft,"current":snapshot.revision==draft.episode_revision && snapshot.coverage_gaps.is_empty(),
        "evidence_class":semantic::evidence_class(&snapshot,&draft.content).ok(),
        "promotion_eligible":snapshot.revision==draft.episode_revision && promotion_eligible(&snapshot,&draft).is_ok(),
        "episode":snapshot}),
    )
}

pub fn forget(id: &str, revision: &str) -> Result<(), Error> {
    check_id(id)?;
    check_id(revision)?;
    Journal::open(true)?.forget(id, revision)?;
    print(
        &json!({"forgotten":id,"note":"Dependent profile citations are now unavailable and withheld on verified reads."}),
    )
}

fn check_id(id: &str) -> Result<(), Error> {
    if !collection::valid_id(id) {
        return Err("expected a full 64-character id or revision".into());
    }
    Ok(())
}

fn candidate(db: &Journal, draft: &Draft) -> Result<store::CollectedCandidate, Error> {
    let input = db.snapshot(&draft.episode)?;
    if !draft.attested || input.revision != draft.episode_revision {
        return Err("draft needs current human authorship attestation".into());
    }
    promotion_eligible(&input, draft)?;
    let citation = draft
        .content
        .supports
        .first()
        .ok_or("draft has no human citation")?;
    let (index, event) = input
        .events
        .iter()
        .enumerate()
        .find(|(_, e)| e.id == citation.event_id)
        .ok_or("citation unavailable")?;
    let ep = db.episode(&draft.episode)?;
    Ok(store::CollectedCandidate {
        id: draft.id.clone(),
        source: format!("hook:{}", ep.session),
        kind: "possible_hook_habit".into(),
        quote: citation.quote.clone(),
        source_path: journal::path()?.to_string_lossy().into_owned(),
        line_no: index + 1,
        segment_no: 0,
        record_digest: hash(&serde_json::to_value(event)?),
        project_root: input.project_root,
        project: input.project,
        observed_at: ep.observed_at,
        extractor: EXTRACTOR.into(),
        rule_id: draft.id.clone(),
        revision: hash(&json!([
            draft.revision,
            draft.episode_revision,
            draft.attested_episode,
            true
        ])),
        status: "pending".into(),
        present: true,
    })
}

fn promotion_eligible(input: &semantic::EpisodeInput, draft: &Draft) -> Result<(), Error> {
    semantic::validate_for_promotion(input, std::slice::from_ref(&draft.content))?;
    local::validate_current(input, draft)
}

/// All public profile projections revalidate the complete episode receipt,
/// including coverage, revision and explicit attribution, not just a quote.
pub(super) fn current_candidate(c: &store::CollectedCandidate) -> bool {
    if c.extractor != EXTRACTOR || c.id != c.rule_id {
        return false;
    }
    (|| -> Result<bool, Error> {
        let db = Journal::open(false)?;
        let draft = db.draft(&c.id)?;
        let expected = candidate(&db, &draft)?;
        let mut actual = c.clone();
        actual.status = "pending".into();
        actual.present = true;
        Ok(expected == actual)
    })()
    .unwrap_or(false)
}

pub(super) fn require_episode(c: &store::CollectedCandidate, episode: &str) -> Result<(), Error> {
    if c.extractor == EXTRACTOR
        && Journal::open(false)?
            .draft(&c.id)?
            .attested_episode
            .as_deref()
            != Some(episode)
    {
        return Err(
            "hook evidence must retain the task identity confirmed during authorship attestation"
                .into(),
        );
    }
    Ok(())
}

pub fn propose(
    id: &str,
    revision: &str,
    episode: &str,
    attest_human: bool,
    target: Option<i64>,
) -> Result<(), Error> {
    check_id(id)?;
    check_id(revision)?;
    if !attest_human {
        return Err("inspect the draft and use --attest-human only after confirming that the cited words are the person's own, not pasted, delegated or automatically generated text".into());
    }
    if !std::io::stdin().is_terminal() {
        return Err("authorship attestation requires the author's interactive terminal".into());
    }
    let task = super::habit::episode(episode)?;
    let mut journal = Journal::open(true)?;
    let draft = journal.draft(id)?;
    if !draft.content.contradictions.is_empty() {
        return Err(
            "draft has counterevidence; resolve and qualify the hypothesis before proposing it"
                .into(),
        );
    }
    let draft = journal.attest(id, revision, &task)?;
    let selected = candidate(&journal, &draft)?;
    let ep = journal.episode(&draft.episode)?;
    let source_id = selected.source.clone();
    let candidates = journal
        .attested_drafts(&ep.session)?
        .iter()
        .filter_map(|d| candidate(&journal, d).ok())
        .collect::<Vec<_>>();
    if !candidates
        .iter()
        .any(|candidate| candidate.id == selected.id)
    {
        return Err("selected draft is no longer current; inspect its episode again".into());
    }
    let source = store::CollectionSource {
        source: source_id.clone(),
        source_path: selected.source_path.clone(),
        project_root: ep.project_root,
        project: ep.project,
        repository: ep.repository,
        snapshot_digest: hash(&serde_json::to_value(&candidates)?),
        extractor: EXTRACTOR.into(),
        bytes: serde_json::to_vec(&candidates)?.len(),
        lines: candidates.len(),
    };
    let path = store::ProfileStore::db_path().ok_or("could not resolve profile store")?;
    profile::mutate_private_store(
        &path,
        |_| Ok(ControlFlow::Continue(())),
        |db, ()| {
            if !current_candidate(&selected) {
                return Err("hook evidence changed before transfer".into());
            }
            db.collect_candidates(&[store::CollectionBatch { source, candidates }])?;
            db.set_source_sync_enabled(&source_id, &selected.project_root, false)?;
            Ok(())
        },
    )?;
    curation::propose_habit(
        &selected.id,
        &selected.revision,
        curation::HabitDraft {
            episode: task,
            when: draft.content.when,
            behavior: draft.content.behavior,
            outcome: "Unknown; not established by captured evidence.".into(),
            exception: draft.content.exception,
            global: false,
            role: draft.content.role.unwrap_or_default(),
            workflow: draft.content.workflow.unwrap_or_default(),
        },
        target,
    )
}
