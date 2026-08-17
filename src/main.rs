mod codegen;
mod naming;
mod nix;

use anyhow::{bail, Context, Result};
use clap::Parser;
use nix::DerivationGraph;
use std::path::PathBuf;
use std::process::Command;

/// Feed in one or more nix flake outputs; get back a buck2 project where
/// every derivation in their build closure is its own target.
#[derive(Parser, Debug)]
#[command(name = "flake2buck", version, about)]
struct Cli {
    /// A flake installable to pull in, e.g. `.#hello`, `.`, or
    /// `github:NixOS/nixpkgs#hello`. Repeat to bundle multiple outputs into
    /// one generated project. `#default` is assumed if no `#attr` is given.
    #[arg(long = "flake", required = true)]
    flakes: Vec<String>,

    /// Directory to write the generated buck2 project into. Created if
    /// missing; must be empty (or absent) unless --force is given.
    #[arg(long, short)]
    out: PathBuf,

    /// Overwrite an existing, non-empty --out directory.
    #[arg(long)]
    force: bool,
}

fn normalize_flake_ref(raw: &str) -> String {
    if raw.contains('#') {
        raw.to_string()
    } else {
        format!("{raw}#default")
    }
}

fn check_nix_available() -> Result<()> {
    let ok = Command::new("nix")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        bail!("`nix` was not found on PATH (or `nix --version` failed). flake2buck shells out to nix to resolve the flake's dependency graph (and to pre-build the handful of nix-internal builtins buck2 can't reimplement itself), so it needs to be installed.");
    }
    Ok(())
}

fn prepare_out_dir(out: &PathBuf, force: bool) -> Result<()> {
    if out.exists() {
        let non_empty = std::fs::read_dir(out)
            .with_context(|| format!("reading {}", out.display()))?
            .next()
            .is_some();
        if non_empty && !force {
            bail!(
                "{} already exists and is not empty; pass --force to generate into it anyway",
                out.display()
            );
        }
    } else {
        std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    }
    Ok(())
}

/// Picks the output to alias a requested flake ref at: nix's own declared
/// default output (`preferred`, from `nix::default_output_name`) if it names
/// one of the outputs actually present; else "out" if present; else
/// whichever output name sorts first. The middle two are a defensive
/// fallback for the rare case `.outputName` couldn't be determined — most
/// packages don't override their default output, so "out" is right far more
/// often than not, but curl (outputBin = "bin") is a real counterexample
/// this was silently wrong for before `default_output_name` existed.
fn primary_output(outputs: &std::collections::HashMap<String, String>, preferred: Option<&str>) -> Option<String> {
    if let Some(name) = preferred {
        if let Some(path) = outputs.get(name) {
            return Some(path.clone());
        }
    }
    if let Some(path) = outputs.get("out") {
        return Some(path.clone());
    }
    outputs
        .iter()
        .min_by_key(|(name, _)| name.to_string())
        .map(|(_, path)| path.clone())
}

/// Dedupes alias names across requested flake refs by suffixing `_2`, `_3`, ...
fn unique_alias(taken: &mut std::collections::HashSet<String>, base: String) -> String {
    if taken.insert(base.clone()) {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}_{n}");
        if taken.insert(candidate.clone()) {
            eprintln!("flake2buck: alias name \"{base}\" was already taken; using \"{candidate}\" instead");
            return candidate;
        }
        n += 1;
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    check_nix_available()?;

    let flake_refs: Vec<String> = cli.flakes.iter().map(|f| normalize_flake_ref(f)).collect();

    let mut graph = DerivationGraph::default();
    let mut alias_names_taken = std::collections::HashSet::new();
    let mut lock_roots = Vec::new();

    for flake_ref in &flake_refs {
        eprintln!("flake2buck: resolving {flake_ref}...");
        let output = nix::resolve_flake_output(flake_ref)
            .with_context(|| format!("failed to resolve {flake_ref}"))?;

        eprintln!("flake2buck: reading build closure of {flake_ref} ({})...", output.drv_path);
        graph
            .merge_recursive_closure(&output.drv_path)
            .with_context(|| format!("failed to read the derivation closure of {flake_ref}"))?;

        let preferred_output = nix::default_output_name(flake_ref)
            .with_context(|| format!("failed to determine the default output of {flake_ref}"))?;
        let Some(primary_path) = primary_output(&output.outputs, preferred_output.as_deref()) else {
            bail!("{flake_ref} ({}) has no outputs at all", output.drv_path);
        };
        let alias = unique_alias(&mut alias_names_taken, naming::alias_name_for_attr(flake_ref));
        graph.roots.push((alias.clone(), primary_path.clone()));
        lock_roots.push(serde_json::json!({
            "alias": alias,
            "flake_ref": flake_ref,
            "drv_path": output.drv_path,
            "outputs": output.outputs,
        }));
    }

    eprintln!(
        "flake2buck: {} derivations in the closure; pre-building any that use a nix builtin builder buck2 can't re-run itself...",
        graph.nodes.len()
    );
    graph.realize_unsupported_builtins()?;

    prepare_out_dir(&cli.out, cli.force)?;

    let lock_json = serde_json::json!({
        "generated_by": "flake2buck",
        "flakes": cli.flakes,
        "roots": lock_roots,
        "derivation_count": graph.nodes.len(),
    });
    codegen::write_project(&cli.out, &graph, &lock_json)?;

    let target_count = graph.all_store_paths().len();
    eprintln!(
        "flake2buck: wrote a buck2 project with {target_count} targets ({} aliased root(s)) to {}",
        graph.roots.len(),
        cli.out.display()
    );
    for (alias, _) in &graph.roots {
        eprintln!("  buck2 build //:{alias}");
    }

    Ok(())
}
