//! Which container runs a project? Read the docker-compose file next to
//! (or above) it: a service that bind-mounts the project directory runs
//! it, and its base image tells the platform (Alpine = musl, else glibc).

use crate::npm::Platform;
use serde_yaml::Value;
use std::path::{Path, PathBuf};

const FILES: &[&str] = &["docker-compose.yml", "docker-compose.yaml", "compose.yml", "compose.yaml"];

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn expand(s: &str, args: &std::collections::HashMap<String, String>) -> String {
    // ${VAR:-default} / ${VAR} / $VAR, build args first, then the default.
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let r = &rest[i + 1..];
        if let Some(body) = r.strip_prefix('{') {
            if let Some(j) = body.find('}') {
                let inner = &body[..j];
                let (name, def) = inner.split_once(":-").unwrap_or((inner, ""));
                out.push_str(args.get(name).map(|s| s.as_str()).unwrap_or(def));
                rest = &body[j + 1..];
                continue;
            }
        }
        let n: String = r.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        out.push_str(args.get(&n).map(|s| s.as_str()).unwrap_or(""));
        rest = &r[n.len()..];
    }
    out.push_str(rest);
    out
}

/// Base image of `target` (or the last stage) in a Dockerfile, following
/// `FROM <stage>` references.
fn base_image(dockerfile: &Path, target: Option<&str>, args: &std::collections::HashMap<String, String>) -> Option<String> {
    let text = std::fs::read_to_string(dockerfile).ok()?;
    let mut stages: Vec<(Option<String>, String)> = Vec::new();
    let mut global_args = args.clone();
    for line in text.lines() {
        let l = line.trim();
        let up = l.to_ascii_uppercase();
        if up.starts_with("ARG ") && stages.is_empty() {
            if let Some((k, v)) = l[4..].trim().split_once('=') {
                global_args.entry(k.trim().to_string()).or_insert_with(|| v.trim().trim_matches('"').to_string());
            }
        }
        if !up.starts_with("FROM ") {
            continue;
        }
        let parts: Vec<&str> = l.split_whitespace().filter(|p| !p.starts_with("--")).collect();
        let img = expand(parts.get(1)?, &global_args);
        let name = if parts.len() >= 4 && parts[2].eq_ignore_ascii_case("as") { Some(parts[3].to_string()) } else { None };
        stages.push((name, img));
    }
    let mut cur = match target {
        Some(t) => stages.iter().find(|s| s.0.as_deref() == Some(t))?.1.clone(),
        None => stages.last()?.1.clone(),
    };
    for _ in 0..8 {
        match stages.iter().find(|s| s.0.as_deref() == Some(cur.as_str())) {
            Some(s) => cur = s.1.clone(),
            None => break,
        }
    }
    Some(cur)
}

fn mounts_root(svc: &Value, compose_dir: &Path, root: &Path) -> bool {
    let Some(vols) = svc.get("volumes").and_then(|v| v.as_sequence()) else { return false };
    for v in vols {
        let src = match v {
            Value::String(s) => {
                let src = s.split(':').next().unwrap_or("");
                if !(src.starts_with('.') || src.starts_with('/') || src.starts_with('~')) {
                    continue; // named volume
                }
                src.to_string()
            }
            Value::Mapping(_) => {
                if v.get("type").and_then(|t| t.as_str()) != Some("bind") {
                    continue;
                }
                v.get("source").and_then(|s| s.as_str()).unwrap_or("").to_string()
            }
            _ => continue,
        };
        let p = if let Some(r) = src.strip_prefix("~/") { crate::home::dirs_home().join(r) } else { compose_dir.join(&src) };
        let p = canon(&p);
        if root.starts_with(&p) {
            return true;
        }
    }
    false
}

/// Platform, a human reason, and the base image of the container running `root`.
pub fn container_platform(root: &Path) -> Option<(Platform, String)> {
    container(root).map(|(p, why, _)| (p, why))
}

pub fn container(root: &Path) -> Option<(Platform, String, String)> {
    // Several services may mount the directory (a PHP web server and a Node
    // container, say): the one with a Node image runs the node_modules.
    let all = containers(root);
    all.iter().find(|c| c.2.contains("node")).or(all.first()).cloned()
}

fn containers(root: &Path) -> Vec<(Platform, String, String)> {
    let mut found = Vec::new();
    let root = canon(root);
    let mut dir = Some(root.as_path());
    for _ in 0..3 {
        let Some(d) = dir else { break };
        for f in FILES {
            let cf = d.join(f);
            let Ok(text) = std::fs::read_to_string(&cf) else { continue };
            let Ok(doc) = serde_yaml::from_str::<Value>(&text) else { continue };
            let Some(services) = doc.get("services").and_then(|s| s.as_mapping()) else { continue };
            for (name, svc) in services {
                if !mounts_root(svc, d, &root) {
                    continue;
                }
                let mut args = std::collections::HashMap::new();
                let image = if let Some(img) = svc.get("image").and_then(|i| i.as_str()).filter(|_| svc.get("build").is_none()) {
                    Some(img.to_string())
                } else {
                    let b = svc.get("build");
                    let (ctx, file, target) = match b {
                        Some(Value::String(c)) => (c.clone(), "Dockerfile".to_string(), None),
                        Some(m @ Value::Mapping(_)) => {
                            if let Some(a) = m.get("args").and_then(|a| a.as_mapping()) {
                                for (k, v) in a {
                                    if let (Some(k), Some(v)) = (k.as_str(), v.as_str()) {
                                        args.insert(k.to_string(), v.to_string());
                                    }
                                }
                            }
                            (
                                m.get("context").and_then(|c| c.as_str()).unwrap_or(".").to_string(),
                                m.get("dockerfile").and_then(|c| c.as_str()).unwrap_or("Dockerfile").to_string(),
                                m.get("target").and_then(|c| c.as_str()).map(String::from),
                            )
                        }
                        _ => continue,
                    };
                    base_image(&d.join(&ctx).join(&file), target.as_deref(), &args)
                };
                let Some(image) = image else { continue };
                let cpu = match svc.get("platform").and_then(|p| p.as_str()) {
                    Some(p) if p.contains("amd64") => "x64".to_string(),
                    Some(p) if p.contains("arm64") => "arm64".to_string(),
                    _ => Platform::host().cpu,
                };
                let libc = if image.contains("alpine") { "musl" } else { "glibc" };
                let p = Platform { os: "linux".into(), cpu, libc: libc.into() };
                let why = format!("container {} ({image}) in {}", name.as_str().unwrap_or("?"), cf.file_name().unwrap().to_string_lossy());
                found.push((p, why, image));
            }
        }
        if !found.is_empty() {
            break; // the nearest compose file decides
        }
        dir = d.parent();
    }
    found
}
