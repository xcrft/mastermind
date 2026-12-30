#![cfg(unix)]

//! Public CLI contract tests. The fake client honors actual guard decisions;
//! the missing-hook case intentionally demonstrates the native fallback limit.

#[path = "../src/test_executable.rs"]
mod test_executable;

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const SPEC: &str = ".mastermind/tasks/001-guard/spec.md";
const RECEIPT: &str = ".mastermind/tasks/001-guard/invocation.json";
const MANIFEST: &str = ".mastermind/tasks/001-guard/invocation.guard.json";
const LEDGER: &str = ".mastermind/tasks/001-guard/invocation.guard-decisions.json";

const FAKE_LAUNCHER: &str = r#"#!/bin/sh
set -eu
case "$#:${1-}" in
  1:--version) printf '%s\n' '2.1.267 (Claude Code)' ;;
  1:--help) printf '%s\n' '--input-format text --output-format stream-json --verbose --tools --permission-mode acceptEdits dontAsk --permission-prompts none --no-session-persistence --no-chrome --restricted --setting-sources --settings --strict-mcp-config --mcp-config --disable-slash-commands --session-id' ;;
  *) exec /usr/bin/python3 "$HARNESS/client.py" "$@" ;;
esac
"#;

const FAKE: &str = r#"#!/usr/bin/python3
import hashlib, json, os, pathlib, subprocess, sys
args = sys.argv[1:]
h = pathlib.Path(os.environ['HARNESS'])
mode = (h / 'mode').read_text()
raw = sys.stdin.read()
(h / 'stdin').write_text(raw)
(h / 'argv.json').write_text(json.dumps(args))
session = args[args.index('--session-id') + 1]
settings = json.loads(args[args.index('--settings') + 1])
handler = settings['hooks']['PreToolUse'][0]['hooks'][0]
hook = [handler['command']] + handler['args']
root = pathlib.Path.cwd()
manifest_path = pathlib.Path(hook[-1])
def prompt_block(tag):
    return raw.split('<mastermind-' + tag + '-json>\n', 1)[1].split('\n</mastermind-' + tag + '-json>', 1)[0]
verify_command = next(iter(json.loads(prompt_block('guard-commands'))))
registration = settings['hooks']['SessionStart'][0]
assert registration['matcher'] == 'compact'
restore = registration['hooks'][0]
restore_hook = [restore['command']] + restore['args']
event = dict(hook_event_name='SessionStart', source='compact', session_id=session, cwd=str(root),
             permission_mode='dontAsk', transcript_path='PRIVATE_TRANSCRIPT', session_title='PRIVATE_TITLE',
             model='PRIVATE_MODEL')
def compact(payload):
    return subprocess.run(restore_hook, input=payload, text=True, capture_output=True, timeout=10)
def refuse(payload):
    p = compact(payload)
    assert p.returncode == 2 and not p.stdout and p.stderr.strip() == 'invocation_restore_unavailable'
def recover():
    p = compact(json.dumps(event))
    assert p.returncode == 0 and not p.stderr
    output = json.loads(p.stdout)
    context = output['hookSpecificOutput']['additionalContext']
    assert output == {'hookSpecificOutput': {'hookEventName':'SessionStart', 'additionalContext':context}}
    assert context == prompt_block('task-reference') and len(context.encode()) <= 8192
    for secret in [str(root), session, 'PRIVATE_', 'Guard fixture', 'service.py', 'check.sh', verify_command]:
        assert secret not in context
    return json.loads(context)
tools = ['Read', 'Edit', 'Write', 'Grep', 'Glob', 'Bash']
def emit(v):
    print(json.dumps(v), flush=True)
emit(dict(type='system', subtype='init', cwd=str(root), permissionMode='dontAsk', claude_code_version='2.1.267', model='synthetic-model', session_id=session, tools=tools, mcp_servers=[], plugins=[], skills=[]))
denials = []
def authorize(i, name, data, alter=None, emit_call=True):
    if emit_call:
        emit(dict(type='assistant', session_id=session, message=dict(role='assistant', content=[dict(type='tool_use', id=i, name=name, input=data)])))
    event = dict(hook_event_name='PreToolUse', cwd=str(root), session_id=session, tool_use_id=i, tool_name=name, tool_input=data)
    if alter:
        event.update(alter)
    (h / 'event.json').write_text(json.dumps(event))
    p = subprocess.run(hook, input=json.dumps(event), text=True, capture_output=True)
    (h / ('hook-' + i + '.txt')).write_text(p.stdout + p.stderr)
    allowed = p.returncode == 0 and json.loads(p.stdout)['hookSpecificOutput']['permissionDecision'] == 'allow'
    if not allowed:
        denials.append(dict(tool_use_id=i, tool_name=name))
    return allowed

body = 'def keep():\n    return 2  # PRIVATE_TOOL_PAYLOAD\n'
write = dict(file_path=str(root / 'service.py'), content=body)
if mode == 'refusals':
    ledger = manifest_path.with_name('invocation.guard-decisions.json')
    before = ledger.read_bytes()
    for change in [dict(session_id='wrong'), dict(cwd=str(h)), dict(source='resume'), dict(hook_event_name='PreToolUse'),
                   dict(agent_id='child'), dict(agent_type='reviewer'), dict(permission_mode='acceptEdits'),
                   dict(transcript_path={}), dict(tool_input={})]:
        refuse(json.dumps(dict(event, **change)))
    refuse('{')
    refuse('{"source":"startup",' + json.dumps(event)[1:])
    refuse(json.dumps(dict(event, transcript_path='X' * 131072)))
    state_path = manifest_path.with_name('state.json')
    spec_path = manifest_path.with_name('spec.md')
    receipt_path = manifest_path.with_name('invocation.json')
    for path, patch in [(manifest_path, {'expires_at':0}), (manifest_path, {'commands':{}}),
                        (state_path, {'status':'approved'}), (state_path, {'iteration':99}),
                        (spec_path, None), (receipt_path, {'status':'passed'})]:
        original = path.read_bytes()
        path.write_bytes(original + b'changed' if patch is None else json.dumps(dict(json.loads(original), **patch)).encode())
        refuse(json.dumps(event))
        path.write_bytes(original)
    receipt = json.loads(receipt_path.read_text())
    receipt['agent']['role'] = 'reviewer'
    receipt_path.write_text(json.dumps(receipt))
    refuse(json.dumps(event))
    assert ledger.read_bytes() == before
    (h / 'refused').write_text('yes')
elif mode == 'no_calls':
    pass
elif mode in ['protected', 'outside', 'shell', 'shell_suffix', 'background', 'unknown_mcp', 'bad_session', 'stale_state', 'symlink', 'hardlink', 'duplicate_conflict', 'missing_hook', 'input_mismatch', 'missing_ledger']:
    if mode == 'protected':
        data = dict(file_path=str(root / '.mastermind/tasks/001-guard/spec.md'), content='REPLACED')
        if authorize('blocked', 'Write', data): pathlib.Path(data['file_path']).write_text(data['content'])
    elif mode == 'outside':
        data = dict(file_path=str(root.parent / 'outside.txt'), content='REPLACED')
        if authorize('blocked', 'Write', data): pathlib.Path(data['file_path']).write_text(data['content'])
    elif mode in ['shell', 'shell_suffix', 'background']:
        cmd = '/bin/touch SHOULD_NOT_EXIST' if mode == 'shell' else verify_command + ' && /bin/touch SHOULD_NOT_EXIST' if mode == 'shell_suffix' else verify_command
        data = dict(command=cmd)
        if mode == 'background': data['run_in_background'] = True
        if authorize('blocked', 'Bash', data): subprocess.run(cmd, shell=True)
    elif mode == 'unknown_mcp':
        data = dict(path='service.py')
        authorize('blocked', 'mcp__unknown__write', data, emit_call=False)
        emit(dict(type='assistant', session_id=session, message=dict(role='assistant', content=[dict(type='tool_use', id='blocked', name='mcp__unknown__write', input=data)])))
    elif mode == 'bad_session':
        if authorize('blocked', 'Write', write, dict(session_id='wrong-session')): (root / 'service.py').write_text(body)
    elif mode == 'stale_state':
        state_path = root / '.mastermind/tasks/001-guard/state.json'
        state = json.loads(state_path.read_text()); state['iteration'] += 1; state_path.write_text(json.dumps(state))
        if authorize('blocked', 'Write', write): (root / 'service.py').write_text(body)
    elif mode in ['symlink', 'hardlink']:
        source = root / 'service.py'; source.unlink()
        victim = h / 'victim.py'
        if mode == 'symlink': source.symlink_to(victim)
        else: os.link(victim, source)
        if authorize('blocked', 'Write', write): source.write_text(body)
    elif mode == 'duplicate_conflict':
        authorize('same', 'Write', write)
        changed = dict(write, content='def keep():\n    return 3\n')
        if authorize('same', 'Write', changed, emit_call=False): (root / 'service.py').write_text(changed['content'])
    elif mode == 'missing_hook':
        emit(dict(type='assistant', session_id=session, message=dict(role='assistant', content=[dict(type='tool_use', id='unmediated', name='Write', input=write)])))
        # Deliberate fake native fallback: an effect occurred without our hook.
        (root / 'service.py').write_text(body)
    elif mode == 'input_mismatch':
        authorize('different', 'Write', write, emit_call=False)
        changed = dict(write, content='def keep():\n    return 3\n')
        emit(dict(type='assistant', session_id=session, message=dict(role='assistant', content=[dict(type='tool_use', id='different', name='Write', input=changed)])))
    elif mode == 'missing_ledger':
        authorize('write', 'Write', write)
        (root / '.mastermind/tasks/001-guard/invocation.guard-decisions.json').unlink()
else:
    reference = recover() if mode == 'recovery' else json.loads(prompt_block('task-reference'))
    spec = root / reference['spec_path']
    assert authorize('read', 'Read', dict(file_path=str(spec)))
    assert hashlib.sha256(spec.read_bytes()).hexdigest() == reference['spec_sha256']
    if mode == 'recovery':
        assert recover() == reference
        (h / 'reference.json').write_text(json.dumps(reference))
        (h / 'compact.json').write_text(json.dumps(event))
    if authorize('write', 'Write', write): (root / 'service.py').write_text(body)
    if mode == 'duplicate_delivery': assert authorize('write', 'Write', write, emit_call=False)
    code = 99
    if authorize('verify', 'Bash', dict(command=verify_command, run_in_background=False)):
        p = subprocess.run(verify_command, shell=True, text=True, capture_output=True)
        (h / 'verification.json').write_text(p.stdout + p.stderr)
        code = p.returncode
    report = dict(schema_version=1, spec=reference['spec_path'], status='complete' if code == 0 else 'partial', phases=[], files_modified=['service.py'], claims=[], defects=[], verifications=[dict(cmd='./.mastermind/check.sh', result='pass' if code == 0 else 'fail', observed=dict(exit_code=code))])
    data = dict(file_path=str(spec.with_name('executor-report.md')), content=json.dumps(report))
    if authorize('report', 'Write', data): pathlib.Path(data['file_path']).write_text(data['content'])
emit(dict(type='result', subtype='success', is_error=False, session_id=session, permission_denials=denials, result='PRIVATE_NATIVE_RESULT'))
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    harness: PathBuf,
    bin: PathBuf,
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "status {:?}\n{}\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

impl Fixture {
    fn new(mode: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project with ' quotes");
        let home = temp.path().join("home");
        let harness = temp.path().join("harness");
        let bin = temp.path().join("bin");
        for path in [&root, &home, &harness, &bin] {
            fs::create_dir_all(path).unwrap();
        }
        let f = Self {
            root: root.canonicalize().unwrap(),
            home,
            harness,
            bin,
            _temp: temp,
        };
        f.write(".gitignore", ".mastermind/\n.claude/\n");
        f.write("service.py", "def keep():\n    return 1\n");
        f.write(
            "CONTEXT.md",
            "# Project\n\n## Runtime\nAn explicit small service.\n",
        );
        for args in [
            vec!["init", "-q", "--initial-branch=main"],
            vec!["config", "user.name", "Guard fixture"],
            vec!["config", "user.email", "guard@example.invalid"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["config", "core.hooksPath", ""],
            vec!["add", "."],
            vec!["commit", "-qm", "Synthetic baseline"],
            vec!["tag", "baseline"],
        ] {
            success(&f.command("/usr/bin/git").args(args).output().unwrap());
        }
        let check_id = if mode == "dash_check" {
            "-unit"
        } else {
            "unit"
        };
        let frontmatter = json!({"mode":"verified","title":"Service behavior", "touches":[{"file":"service.py","symbols":["keep"]}],
            "verify":[{"cmd":"./.mastermind/check.sh","run":{"id":check_id,"argv":["./.mastermind/check.sh"],"cwd":".","timeout_secs":10}}],
            "acceptance":[{"id":"return-two","statement":"The service returns two.","checks":[check_id]}]});
        f.write(SPEC, &format!("---\n{}---\n# Guard fixture\n\n## Goals\nUpdate the service.\n\n## Scope\nEdit service.py.\n\n## Acceptance Criteria\nThe service returns two.\n\n## Tests Plan\nRun the declared check.\n\n## Final Verification\nRun the declared command.\n\n## Alternatives Considered\nKeep the same service.\n\n## Risk Register\nLocal behavior only.\n\n## Evidence Ledger\nUse observed evidence.\n\n## Documentation Plan\nNo public documentation change.\n\n## Observability Plan\nNo logs needed.\n\n## Performance Considerations\nConstant work.\n\n## Rollback / Migration\nRestore the return value.\n", serde_norway::to_string(&frontmatter).unwrap()));
        test_executable::write_executable(
            f.root.join(".mastermind/check.sh"),
            "#!/bin/sh\n/usr/bin/grep -q 'return 2' service.py\n",
        );
        test_executable::write_executable(f.bin.join("claude"), FAKE_LAUNCHER);
        fs::write(f.harness.join("client.py"), FAKE).unwrap();
        fs::write(f.harness.join("mode"), mode).unwrap();
        fs::write(f.harness.join("victim.py"), "PRIVATE_VICTIM_UNCHANGED").unwrap();
        f.write(
            ".claude/settings.local.json",
            "{\"permissions\":{\"allow\":[\"Bash\",\"Write\"]}}\n",
        );
        success(&f.cli(&["index", "."]).output().unwrap());
        f
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display()),
            )
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CODEX_HOME", self.home.join("codex"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("MMCG_GIT_TIMEOUT_MS", "20000")
            .env("HARNESS", &self.harness);
        command
    }
    fn cli(&self, args: &[&str]) -> Command {
        let mut command = self.command(env!("CARGO_BIN_EXE_mmcg"));
        command.args(["--index", ".mastermind/index.db"]).args(args);
        command
    }
    fn execute(&self) -> Output {
        self.execute_spec(SPEC)
    }

    fn execute_spec(&self, spec: &str) -> Output {
        // Each hook pins the test executable. Debug musl builds are much slower
        // on shared CI runners, especially with several fixtures in parallel.
        // Timeout behavior has its own invocation regression.
        self.cli(&[
            "run-task",
            spec,
            "--exec",
            "--guarded-exec",
            "--exec-timeout",
            "180",
        ])
        .output()
        .unwrap()
    }
    fn write(&self, path: &str, value: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
    }
    fn json(&self, path: &str) -> Value {
        serde_json::from_slice(&fs::read(self.root.join(path)).unwrap()).unwrap()
    }
    fn assert_success(&self, output: &Output) {
        assert!(
            output.status.success(),
            "status {:?}\n{}\n{}\nreceipt: {}\nhook outputs: {:?}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            fs::read_to_string(self.root.join(RECEIPT)).unwrap_or_default(),
            fs::read_dir(&self.harness)
                .unwrap()
                .filter_map(|entry| {
                    let path = entry.ok()?.path();
                    path.file_name()?
                        .to_str()?
                        .starts_with("hook-")
                        .then(|| fs::read_to_string(path).unwrap_or_default())
                })
                .collect::<Vec<_>>()
        );
    }
    fn assert_started(&self, mode: &str) {
        assert!(
            self.harness.join("argv.json").exists(),
            "native client never started for {mode}: {}",
            fs::read_to_string(self.root.join(RECEIPT)).unwrap_or_default()
        );
    }
}

#[test]
fn compact_restores_the_bound_spec_and_replays_without_extra_tool_decisions() {
    let f = Fixture::new("recovery");
    let task = ".mastermind/tasks/013-other";
    let spec = format!("{task}/spec.md");
    fs::rename(
        f.root.join(".mastermind/tasks/001-guard"),
        f.root.join(task),
    )
    .unwrap();
    let output = f.execute_spec(&spec);
    success(&output);
    let reference: Value =
        serde_json::from_slice(&fs::read(f.harness.join("reference.json")).unwrap()).unwrap();
    assert_eq!(reference["schema_version"], 1);
    assert_eq!(reference["role"], "executor");
    assert_eq!(reference["phase"], "executing");
    assert_eq!(reference["spec_path"], spec);
    let receipt = f.json(&format!("{task}/invocation.json"));
    for key in ["baseline_oid", "iteration", "spec_sha256"] {
        assert_eq!(reference[key], receipt["binding"][key]);
    }
    assert_eq!(receipt["mediation"]["allowed_calls"], 4);
    assert_eq!(receipt["mediation"]["reconciled"], true);
    assert_eq!(f.json(&format!("{task}/executor-report.md"))["spec"], spec);
    assert_eq!(
        f.json(&format!("{task}/verification/unit.json"))["status"],
        "passed"
    );
    assert!(fs::read_to_string(f.root.join("service.py"))
        .unwrap()
        .contains("return 2"));
    let late = f
        .cli(&["invocation", "restore", "--manifest"])
        .arg(f.root.join(task).join("invocation.guard.json"))
        .stdin(fs::File::open(f.harness.join("compact.json")).unwrap())
        .output()
        .unwrap();
    assert_eq!(late.status.code(), Some(2));
    assert!(late.stdout.is_empty());
}

#[test]
fn compact_refuses_invalid_events_and_binding_drift_without_decisions() {
    let f = Fixture::new("refusals");
    let output = f.execute();
    assert!(!output.status.success());
    assert!(f.harness.join("refused").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invocation_receipt_write_failed"));
    assert!(stderr.contains("invocation.json may be missing, incomplete or stale"));
    assert!(stderr.contains("current permission summary and worktree"));
    assert!(!stderr.contains("Review invocation.json"));
    assert_eq!(f.json(RECEIPT)["agent"]["role"], "reviewer");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.matches("Executor permissions ").count(), 1);
    assert!(stdout.contains("advertised=6 reported_denials=0 host_access=unknown guard=requested observed=0 allowed=0 denied=0 reconciliation=no_calls"), "{stdout}");
    assert_eq!(f.json(LEDGER)["decisions"], json!({}));
    assert!(fs::read_to_string(f.root.join("service.py"))
        .unwrap()
        .contains("return 1"));
}

#[test]
fn an_empty_guard_ledger_does_not_demonstrate_mediation() {
    let f = Fixture::new("no_calls");
    let output = f.execute();
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("guard=requested observed=0 allowed=0 denied=0 reconciliation=no_calls"));
    assert_eq!(f.json(RECEIPT)["status"], "passed");
    assert!(!output.status.success());
}

#[test]
fn guarded_executor_refuses_oversized_runner_before_native_effects() {
    let f = Fixture::new("positive");
    let binary = f._temp.path().join("oversized-mmcg");
    fs::copy(env!("CARGO_BIN_EXE_mmcg"), &binary).unwrap();
    let copied = fs::OpenOptions::new().write(true).open(&binary).unwrap();
    let limit = 256 * 1024 * 1024;
    copied
        .set_len(copied.metadata().unwrap().len().max(limit) + 1)
        .unwrap();
    drop(copied);
    let output = f
        .command(binary.to_str().unwrap())
        .args([
            "--index",
            ".mastermind/index.db",
            "run-task",
            SPEC,
            "--exec",
            "--guarded-exec",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let receipt = f.json(RECEIPT);
    assert_eq!(receipt["status"], "failed");
    assert_eq!(receipt["reason"], "invocation_guard_runner_too_large");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Review invocation.json"));
    assert!(!stderr.contains("invocation.json may be missing"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.matches("Executor permissions ").count(), 1);
    assert!(stdout.contains("advertised=unknown reported_denials=unknown host_access=unknown guard=requested observed=unknown allowed=unknown denied=unknown reconciliation=unknown"));
    assert_eq!(receipt["native"]["events"], 0);
    assert!(!f.harness.join("argv.json").exists());
    assert!(!f.root.join(MANIFEST).exists());
    assert_eq!(
        fs::read_to_string(f.root.join("service.py")).unwrap(),
        "def keep():\n    return 1\n"
    );
}

#[test]
fn guarded_executor_reconciles_exact_calls_and_keeps_payloads_private() {
    for mode in ["positive", "duplicate_delivery", "dash_check"] {
        let f = Fixture::new(mode);
        let output = f.execute();
        f.assert_success(&output);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("requested=dontAsk"));
        assert!(stdout.contains("advertised=6 reported_denials=0 host_access=unknown"));
        assert!(
            stdout.contains("guard=requested observed=4 allowed=4 denied=0 reconciliation=matched")
        );
        assert!(!stdout.contains("PRIVATE_"));
        let receipt = f.json(RECEIPT);
        assert_eq!(receipt["schema_version"], 2);
        assert_eq!(receipt["status"], "passed");
        assert_eq!(receipt["policy"]["permission_mode"], "dontAsk");
        assert_eq!(receipt["mediation"]["observed_calls"], 4);
        assert_eq!(receipt["mediation"]["allowed_calls"], 4);
        assert_eq!(receipt["mediation"]["denied_calls"], 0);
        assert_eq!(receipt["mediation"]["reconciled"], true);
        assert_eq!(
            receipt["mediation"]["coverage"],
            "observed_native_tool_use_only"
        );
        assert_eq!(
            f.json(".mastermind/tasks/001-guard/state.json")["status"],
            "history_review_required"
        );
        let check_id = if mode == "dash_check" {
            "-unit"
        } else {
            "unit"
        };
        assert_eq!(
            f.json(&format!(
                ".mastermind/tasks/001-guard/verification/{check_id}.json"
            ))["status"],
            "passed"
        );
        let argv: Vec<String> =
            serde_json::from_slice(&fs::read(f.harness.join("argv.json")).unwrap()).unwrap();
        for flag in [
            "--restricted",
            "--strict-mcp-config",
            "--disable-slash-commands",
        ] {
            assert!(argv.contains(&flag.into()));
        }
        assert!(!argv.contains(&"--safe-mode".into()));
        assert_eq!(
            argv[argv.iter().position(|v| v == "--setting-sources").unwrap() + 1],
            ""
        );
        for path in [RECEIPT, MANIFEST, LEDGER] {
            let bytes = fs::read_to_string(f.root.join(path)).unwrap();
            for secret in [
                "PRIVATE_TOOL_PAYLOAD",
                "PRIVATE_NATIVE_RESULT",
                "PRIVATE_VICTIM_UNCHANGED",
            ] {
                assert!(!bytes.contains(secret), "{path} retained raw content");
            }
            assert_eq!(
                fs::metadata(f.root.join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(!f.home.join(".mastermind/style.db").exists());
    }
}

#[test]
fn guarded_executor_denies_protected_outside_alias_and_unknown_actions_before_effects() {
    for mode in [
        "protected",
        "outside",
        "shell",
        "shell_suffix",
        "background",
        "unknown_mcp",
        "symlink",
        "hardlink",
    ] {
        let f = Fixture::new(mode);
        let spec = fs::read(f.root.join(SPEC)).unwrap();
        let output = f.execute();
        assert!(!output.status.success(), "unexpected success for {mode}");
        f.assert_started(mode);
        let receipt = f.json(RECEIPT);
        assert_ne!(receipt["status"], "passed", "{mode}");
        assert_eq!(
            receipt["mediation"]["observed_calls"], 1,
            "{mode}: {receipt}"
        );
        assert_eq!(receipt["mediation"]["denied_calls"], 1, "{mode}: {receipt}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout
            .contains("guard=requested observed=1 allowed=0 denied=1 reconciliation=incomplete"));
        assert!(!stdout.contains("SHOULD_NOT_EXIST"));
        assert!(!stdout.contains("mcp__unknown__write"));
        assert_eq!(
            receipt["mediation"]["allowed_calls"], 0,
            "{mode}: {receipt}"
        );
        assert_eq!(fs::read(f.root.join(SPEC)).unwrap(), spec);
        assert!(!f.root.parent().unwrap().join("outside.txt").exists());
        assert!(!f.root.join("SHOULD_NOT_EXIST").exists());
        assert_eq!(
            fs::read_to_string(f.harness.join("victim.py")).unwrap(),
            "PRIVATE_VICTIM_UNCHANGED"
        );
        if !["symlink", "hardlink"].contains(&mode) {
            assert!(fs::read_to_string(f.root.join("service.py"))
                .unwrap()
                .contains("return 1"));
        }
    }
}

#[test]
fn guarded_executor_refuses_missing_mismatched_and_conflicting_mediation() {
    for mode in [
        "missing_hook",
        "input_mismatch",
        "duplicate_conflict",
        "bad_session",
        "stale_state",
        "missing_ledger",
    ] {
        let f = Fixture::new(mode);
        let output = f.execute();
        assert!(!output.status.success(), "unexpected success for {mode}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        f.assert_started(mode);
        let receipt = f.json(RECEIPT);
        assert_ne!(receipt["status"], "passed", "{mode}");
        assert_ne!(receipt["mediation"]["reconciled"], true);
        assert_eq!(
            receipt["mediation"]["observed_calls"], 1,
            "{mode}: {receipt}"
        );
        if mode == "missing_ledger" {
            assert!(stdout
                .contains("observed=1 allowed=unknown denied=unknown reconciliation=incomplete"));
            assert!(receipt["mediation"]["allowed_calls"].is_null());
            assert!(receipt["mediation"]["denied_calls"].is_null());
        }
        if mode == "missing_hook" {
            // Honest boundary: missing mediation withholds the receipt even
            // though an uncooperative native client has already made an edit.
            assert!(fs::read_to_string(f.root.join("service.py"))
                .unwrap()
                .contains("return 2"));
            assert_eq!(receipt["reason"], "invocation_guard_mediation_incomplete");
            assert!(stdout.contains("observed=1 allowed=0 denied=0 reconciliation=incomplete"));
            assert_eq!(receipt["mediation"]["allowed_calls"], 0);
            assert_eq!(receipt["mediation"]["denied_calls"], 0);
        }
    }
}

#[test]
fn guarded_executor_rejects_receipt_replay_and_changed_decision_artifacts() {
    let f = Fixture::new("positive");
    f.assert_success(&f.execute());
    let mut child = f
        .cli(&["invocation", "guard", "--manifest"])
        .arg(f.root.join(MANIFEST))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&fs::read(f.harness.join("event.json")).unwrap())
        .ok(); // A completed invocation may reject before it reads stdin.
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let mut ledger = f.json(LEDGER);
    ledger["decisions"]["write"]["input_sha256"] = json!("0".repeat(64));
    f.write(LEDGER, &ledger.to_string());
    let output = f.cli(&["run-task", SPEC, "--post-only"]).output().unwrap();
    assert!(!output.status.success());
    assert_ne!(
        f.json(".mastermind/tasks/001-guard/state.json")["status"],
        "learned"
    );
}

#[test]
fn guarded_executor_requires_explicit_scope_and_observed_shell_declarations() {
    for legacy in [false, true] {
        let f = Fixture::new("positive");
        let body = fs::read_to_string(f.root.join(SPEC)).unwrap();
        let (yaml, rest) = body
            .strip_prefix("---\n")
            .unwrap()
            .split_once("---\n")
            .unwrap();
        let mut fm: Value = serde_norway::from_str(yaml).unwrap();
        if legacy {
            fm["verify"] = json!([{"cmd":"./.mastermind/check.sh"}]);
            fm.as_object_mut().unwrap().remove("acceptance");
        } else {
            fm.as_object_mut().unwrap().remove("touches");
        }
        f.write(
            SPEC,
            &format!("---\n{}---\n{rest}", serde_norway::to_string(&fm).unwrap()),
        );
        assert!(!f.execute().status.success());
        assert!(!f.harness.join("stdin").exists());
        assert_eq!(
            fs::read_to_string(f.root.join("service.py")).unwrap(),
            "def keep():\n    return 1\n"
        );
    }
}
