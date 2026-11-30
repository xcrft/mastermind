use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

const WINDOWS_STACK_RESERVE_BYTES: usize = 8 * 1024 * 1024;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ENV");

    let target_os = std::env::var_os("CARGO_CFG_TARGET_OS");
    let target_env = std::env::var_os("CARGO_CFG_TARGET_ENV");
    if target_os.as_deref() == Some(OsStr::new("windows"))
        && target_env.as_deref() == Some(OsStr::new("msvc"))
    {
        println!("cargo:rustc-link-arg-bin=mmcg=/STACK:{WINDOWS_STACK_RESERVE_BYTES}");
    }

    embed_bundled_agents();
}

fn embed_bundled_agents() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_agents = manifest_dir.join("../../../agents/subagents");
    let embedded_agents = manifest_dir.join("embedded/workflow-agents");
    let agents_dir = if repo_agents.is_dir() {
        repo_agents
    } else {
        embedded_agents
    };
    println!("cargo:rerun-if-changed={}", agents_dir.display());

    let mut agents = Vec::new();
    let entries = fs::read_dir(&agents_dir).unwrap_or_else(|error| {
        panic!(
            "bundled workflow agents were not found at {}: {error}",
            agents_dir.display()
        )
    });
    for entry in entries {
        let entry = entry.expect("read bundled workflow agent directory");
        let path = entry.path();
        if path.extension().and_then(OsStr::to_str) != Some("md") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(OsStr::to_str)
            .expect("bundled agent file name must be UTF-8")
            .to_string();
        println!("cargo:rerun-if-changed={}", path.display());
        let absolute = path.canonicalize().unwrap_or(path);
        agents.push((name, absolute));
    }
    agents.sort_by(|left, right| left.0.cmp(&right.0));
    assert!(
        !agents.is_empty(),
        "no bundled workflow agents in {}",
        agents_dir.display()
    );

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("bundled_agents.rs");
    let mut file = fs::File::create(&out).expect("write bundled agent map");
    writeln!(file, "const BUNDLED_AGENT_IDS: &[&str] = &[").unwrap();
    for (name, _) in &agents {
        writeln!(file, "    \"{name}\",").unwrap();
    }
    writeln!(file, "];\n").unwrap();
    writeln!(
        file,
        "fn bundled_agent_text(id: &str) -> Option<&'static str> {{"
    )
    .unwrap();
    writeln!(file, "    match id {{").unwrap();
    for (name, path) in &agents {
        writeln!(
            file,
            "        \"{name}\" => Some(include_str!(r#\"{}\"#)),",
            path.display()
        )
        .unwrap();
    }
    writeln!(file, "        _ => None,").unwrap();
    writeln!(file, "    }}").unwrap();
    writeln!(file, "}}").unwrap();
}
