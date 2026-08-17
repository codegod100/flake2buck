//! All interaction with the `nix` CLI: realizing a flake output, dumping its
//! full build-time derivation graph, and force-realizing any transitive
//! input whose output was substituted straight from a cache and never
//! touched the local store.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

/// Passed on every invocation so this works regardless of the user's
/// nix.conf, since flakes + the new CLI are still gated behind these two
/// experimental features on most installs.
const EXPERIMENTAL_FEATURES: &str = "nix-command flakes";

fn nix_command() -> Command {
    let mut cmd = Command::new("nix");
    cmd.arg("--extra-experimental-features").arg(EXPERIMENTAL_FEATURES);
    cmd
}

fn run_nix_json(mut cmd: Command, what: &str) -> Result<serde_json::Value> {
    let output = cmd.output().with_context(|| format!("failed to run `nix` while {what}"))?;
    if !output.status.success() {
        bail!(
            "`nix` failed while {what}:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).with_context(|| format!("failed to parse nix JSON output while {what}"))
}

#[derive(Debug, Clone)]
pub struct BuiltOutput {
    pub drv_path: String,
    /// output name -> realized store path, e.g. "out" -> /nix/store/...
    pub outputs: HashMap<String, String>,
}

/// Builds a flake installable (e.g. `.#hello`) and returns the drv path plus
/// the store paths of its outputs. This both realizes the requested output
/// and, as a side effect of the build, realizes most of its build-time
/// closure locally.
pub fn build_flake_output(flake_ref: &str) -> Result<Vec<BuiltOutput>> {
    let mut cmd = nix_command();
    cmd.args(["build", "--no-link", "--json", flake_ref]);
    let value = run_nix_json(cmd, &format!("building {flake_ref}"))?;

    let entries = value
        .as_array()
        .with_context(|| format!("expected a JSON array from `nix build --json {flake_ref}`"))?;

    let mut results = Vec::new();
    for entry in entries {
        let drv_path = entry
            .get("drvPath")
            .and_then(|v| v.as_str())
            .with_context(|| format!("missing drvPath in `nix build --json {flake_ref}` output"))?
            .to_string();
        let outputs_val = entry
            .get("outputs")
            .with_context(|| format!("missing outputs in `nix build --json {flake_ref}` output"))?;
        let mut outputs = HashMap::new();
        for (name, path) in outputs_val
            .as_object()
            .with_context(|| "outputs was not a JSON object")?
        {
            let path = path
                .as_str()
                .with_context(|| format!("output {name} was not a string path"))?;
            outputs.insert(name.clone(), path.to_string());
        }
        results.push(BuiltOutput { drv_path, outputs });
    }
    Ok(results)
}

#[derive(Debug, Clone, serde::Deserialize)]
struct RawOutput {
    /// Absent on format-4 nix for fixed-output (content-addressed)
    /// derivations, e.g. `fetchurl`-built `.tar.gz.drv`s — those report
    /// `hash`/`method` instead. The path is still recoverable from the
    /// derivation's own `env.<output name>`, which is always the resolved
    /// store path regardless of format; see `RawDerivation::output_path`.
    #[serde(default)]
    path: Option<String>,
}

/// `inputDrvs`/`inputs.drvs` values come in three shapes depending on nix
/// version: a plain list of output names (classic derivations), an object
/// keyed directly by output name (older dynamic-derivation support), or —
/// on format-4 nix — a fixed `{"outputs": [...], "dynamicOutputs": {...}}`
/// object where the output names are the *value* of `outputs`, not the
/// object's own keys. Try each in turn (most specific first, since a bare
/// `Map` would otherwise also match the format-4 shape and misread its keys
/// as output names).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
enum RawInputDrvOutputs {
    List(Vec<String>),
    Structured {
        outputs: Vec<String>,
        #[serde(rename = "dynamicOutputs", default)]
        #[allow(dead_code)]
        dynamic_outputs: serde_json::Value,
    },
    Map(HashMap<String, serde_json::Value>),
}

impl RawInputDrvOutputs {
    fn output_names(&self) -> Vec<String> {
        match self {
            RawInputDrvOutputs::List(v) => v.clone(),
            RawInputDrvOutputs::Structured { outputs, .. } => outputs.clone(),
            RawInputDrvOutputs::Map(m) => m.keys().cloned().collect(),
        }
    }
}

/// Nix's newer "derivation JSON format 4" (seen starting around Nix 2.35)
/// replaces the flat `inputDrvs` / `inputSrcs` fields with a single nested
/// `inputs: {drvs, srcs}` object. Both shapes are accepted below.
#[derive(Debug, Clone, serde::Deserialize)]
struct RawInputs {
    #[serde(default)]
    drvs: HashMap<String, RawInputDrvOutputs>,
    #[serde(default)]
    srcs: Vec<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct RawDerivation {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "inputDrvs", default)]
    input_drvs: HashMap<String, RawInputDrvOutputs>,
    #[serde(rename = "inputSrcs", default)]
    input_srcs: Vec<String>,
    #[serde(default)]
    inputs: Option<RawInputs>,
    #[serde(default)]
    outputs: HashMap<String, RawOutput>,
    #[serde(default)]
    env: HashMap<String, String>,
    /// Present on derivations built with `__structuredAttrs = true` (most of
    /// nixpkgs' stdenv these days), which moves most attrs — including
    /// `NIX_MAIN_PROGRAM` — out of the plain string-only `env` map and into
    /// this arbitrary-JSON blob instead.
    #[serde(rename = "structuredAttrs", default)]
    structured_attrs: Option<serde_json::Value>,
}

impl RawDerivation {
    /// `inputDrvs`, or `inputs.drvs` on format-4 nix, whichever is present.
    fn effective_input_drvs(&self) -> &HashMap<String, RawInputDrvOutputs> {
        match &self.inputs {
            Some(i) => &i.drvs,
            None => &self.input_drvs,
        }
    }

    /// `inputSrcs`, or `inputs.srcs` on format-4 nix, whichever is present.
    fn effective_input_srcs(&self) -> &[String] {
        match &self.inputs {
            Some(i) => &i.srcs,
            None => &self.input_srcs,
        }
    }

    /// The resolved store path of one of this derivation's outputs.
    /// `outputs.<name>.path` when present; falls back to `env.<name>` for
    /// format-4's fixed-output derivations, which omit `path` entirely.
    fn output_path(&self, name: &str) -> Option<String> {
        self.outputs
            .get(name)
            .and_then(|o| o.path.clone())
            .or_else(|| self.env.get(name).cloned())
    }

    /// The executable name nix's own `nix run` would exec at
    /// `<output>/bin/<name>`, when nixpkgs' stdenv set one (i.e.
    /// `meta.mainProgram` was defined). Not every derivation has one —
    /// packages with no single canonical executable (e.g. `coreutils`)
    /// leave this unset, which is expected.
    fn main_program(&self) -> Option<String> {
        self.env
            .get("NIX_MAIN_PROGRAM")
            .cloned()
            .or_else(|| {
                self.structured_attrs
                    .as_ref()?
                    .get("NIX_MAIN_PROGRAM")?
                    .as_str()
                    .map(String::from)
            })
    }
}

/// Format-4 nix also drops the `/nix/store/` prefix from every store path in
/// its JSON (derivation map keys, `inputDrvs`/`inputs.drvs` keys, and output
/// `path` fields all become bare basenames), unlike older nix which used
/// full paths throughout. The generated BUCK file needs a real filesystem
/// path for its `ln -sf` action, so normalize back to a full path here
/// rather than threading the distinction through the rest of the codebase.
fn to_store_path(s: &str) -> String {
    if s.starts_with('/') {
        s.to_string()
    } else {
        format!("/nix/store/{s}")
    }
}

/// One node of the flattened build closure, indexed by derivation path.
#[derive(Debug, Clone)]
pub struct DerivationNode {
    pub name: Option<String>,
    /// output name -> store path
    pub outputs: HashMap<String, String>,
    /// store paths this derivation's build needed: outputs of its
    /// `inputDrvs` plus its `inputSrcs`, deduped.
    pub build_inputs: Vec<String>,
    /// The executable name at `<out>/bin/<name>`, when nixpkgs set one
    /// (`meta.mainProgram`). `None` for derivations with no single
    /// canonical executable.
    pub main_program: Option<String>,
}

/// The flattened, deduplicated build closure of one or more flake outputs.
#[derive(Debug, Default)]
pub struct DerivationGraph {
    pub nodes: HashMap<String, DerivationNode>,
    /// requested alias name -> primary output store path
    pub roots: Vec<(String, String)>,
}

impl DerivationGraph {
    /// Fetches the full recursive derivation graph rooted at `drv_path` and
    /// merges it in. `nix derivation show --recursive` already walks
    /// `inputDrvs` transitively, so this is a single call per root.
    pub fn merge_recursive_closure(&mut self, drv_path: &str) -> Result<()> {
        let mut cmd = nix_command();
        cmd.args(["derivation", "show", "--recursive", drv_path]);
        let value = run_nix_json(cmd, &format!("reading the derivation closure of {drv_path}"))?;

        // Newer nix (format-4, ~2.35+) wraps the flat drvPath->derivation map
        // this used to return directly in {"derivations": {...}, "version":
        // N}. Detect the wrapper by shape rather than by nix version.
        let value = match value.as_object() {
            Some(obj) if obj.contains_key("version") && obj.get("derivations").is_some_and(|d| d.is_object()) => {
                obj["derivations"].clone()
            }
            _ => value,
        };

        let map = value
            .as_object()
            .with_context(|| format!("expected a JSON object from `nix derivation show --recursive {drv_path}`"))?;

        for (this_drv_path, raw_val) in map {
            let this_drv_path = to_store_path(this_drv_path);
            if self.nodes.contains_key(&this_drv_path) {
                continue;
            }
            let raw: RawDerivation = serde_json::from_value(raw_val.clone())
                .with_context(|| format!("failed to parse derivation {this_drv_path}"))?;

            let mut build_inputs = Vec::new();
            for (input_drv_path, spec) in raw.effective_input_drvs() {
                let Some(input_raw) = map.get(input_drv_path) else {
                    eprintln!(
                        "warning: {this_drv_path} references {input_drv_path}, which was not present in the recursive derivation dump; skipping that edge"
                    );
                    continue;
                };
                let input_raw: RawDerivation = serde_json::from_value(input_raw.clone())
                    .with_context(|| format!("failed to parse derivation {input_drv_path}"))?;
                for output_name in spec.output_names() {
                    if let Some(path) = input_raw.output_path(&output_name) {
                        build_inputs.push(to_store_path(&path));
                    } else {
                        eprintln!(
                            "warning: {input_drv_path} has no output named {output_name} (referenced by {this_drv_path})"
                        );
                    }
                }
            }
            build_inputs.extend(raw.effective_input_srcs().iter().map(|s| to_store_path(s)));
            build_inputs.sort();
            build_inputs.dedup();

            let outputs: HashMap<String, String> = raw
                .outputs
                .keys()
                .filter_map(|name| raw.output_path(name).map(|p| (name.clone(), to_store_path(&p))))
                .collect();
            let main_program = raw.main_program();

            self.nodes.insert(
                this_drv_path,
                DerivationNode {
                    name: raw.name,
                    outputs,
                    build_inputs,
                    main_program,
                },
            );
        }
        Ok(())
    }

    /// Every store path referenced anywhere in the graph: derivation
    /// outputs, plus the raw `inputSrcs` leaves that never got their own
    /// node above.
    pub fn all_store_paths(&self) -> Vec<String> {
        let mut set = std::collections::BTreeSet::new();
        for node in self.nodes.values() {
            for path in node.outputs.values() {
                set.insert(path.clone());
            }
            for path in &node.build_inputs {
                set.insert(path.clone());
            }
        }
        for (_, path) in &self.roots {
            set.insert(path.clone());
        }
        set.into_iter().collect()
    }

    /// Force-realizes any store path in the closure that isn't already on
    /// disk. This matters when an output was substituted straight from a
    /// binary cache: nix never needed to fetch or build one of its own
    /// transitive inputs locally, so that input's store path can be listed
    /// in the derivation graph without actually existing on disk yet.
    pub fn realize_missing(&self) -> Result<()> {
        // Map each missing output store path back to a `drvPath^outputName`
        // installable so `nix build` knows how to produce it.
        let mut installables = Vec::new();
        for (drv_path, node) in &self.nodes {
            for (output_name, path) in &node.outputs {
                if !Path::new(path).exists() {
                    installables.push(format!("{drv_path}^{output_name}"));
                }
            }
        }
        installables.sort();
        installables.dedup();

        if installables.is_empty() {
            return Ok(());
        }

        eprintln!(
            "flake2buck: {} output(s) were never realized locally (substituted output-only from a cache); building them now...",
            installables.len()
        );
        let mut cmd = nix_command();
        cmd.args(["build", "--no-link"]).args(&installables);
        let status = cmd.status().context("failed to run `nix build` while realizing missing outputs")?;
        if !status.success() {
            bail!("`nix build` failed while realizing {} missing output(s)", installables.len());
        }
        Ok(())
    }
}
