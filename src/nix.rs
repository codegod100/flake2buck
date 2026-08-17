//! All interaction with the `nix` CLI: resolving a flake output and dumping
//! its full build-time derivation graph — both pure evaluation, neither ever
//! builds anything — plus a narrow fallback that pre-realizes the handful of
//! nix "builtin" derivation types (other than `builtin:fetchurl`, which the
//! generated buck2 project reimplements itself) that buck2 has no external
//! builder to re-run.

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

/// Newer nix (format-4, ~2.35+) wraps the flat drvPath->derivation map
/// `nix derivation show` used to return directly in
/// `{"derivations": {...}, "version": N}`. Detect the wrapper by shape
/// rather than by nix version, and unwrap it; older nix's response passes
/// through unchanged.
fn unwrap_derivations_envelope(value: serde_json::Value) -> serde_json::Value {
    match value.as_object() {
        Some(obj) if obj.contains_key("version") && obj.get("derivations").is_some_and(|d| d.is_object()) => {
            obj["derivations"].clone()
        }
        _ => value,
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedOutput {
    pub drv_path: String,
    /// output name -> predicted store path. Just evaluated, not necessarily
    /// realized on disk yet — see `DerivationGraph::realize_unsupported_builtins`
    /// and the generated buck2 project's own build-or-symlink fast path.
    pub outputs: HashMap<String, String>,
}

/// Resolves a flake installable (e.g. `.#hello`) to its derivation path and
/// predicted output paths, through evaluation alone. `nix derivation show`
/// reads the `.drv` nix's evaluator already produced; it never invokes a
/// builder, so this never builds anything — unlike the `nix build` this
/// used to shell out to, back when nix still did the actual building.
pub fn resolve_flake_output(flake_ref: &str) -> Result<ResolvedOutput> {
    let mut cmd = nix_command();
    cmd.args(["derivation", "show", flake_ref]);
    let value = run_nix_json(cmd, &format!("resolving {flake_ref}"))?;
    let value = unwrap_derivations_envelope(value);

    let map = value
        .as_object()
        .with_context(|| format!("expected a JSON object from `nix derivation show {flake_ref}`"))?;
    if map.len() != 1 {
        bail!(
            "expected exactly one derivation from `nix derivation show {flake_ref}`, got {}",
            map.len()
        );
    }
    let (drv_path, raw_val) = map.iter().next().expect("checked len == 1 above");
    let drv_path = to_store_path(drv_path);
    let raw: RawDerivation =
        serde_json::from_value(raw_val.clone()).with_context(|| format!("failed to parse derivation {drv_path}"))?;
    let outputs = raw
        .outputs
        .keys()
        .filter_map(|name| raw.output_path(name).map(|p| (name.clone(), to_store_path(&p))))
        .collect();
    Ok(ResolvedOutput { drv_path, outputs })
}

/// For a structured-attrs derivation (`__structuredAttrs = true`, the
/// nixpkgs stdenv default), fetches the exact `.attrs.json` / `.attrs.sh`
/// content a real nix build would write into its build directory, via
/// `nix print-dev-env`. Nix's own core generates `.attrs.sh` — bash
/// `declare`/`declare -a`/`declare -A` statements serialized from the JSON
/// tree — and replicating that serialization ourselves (nested
/// arrays/objects, escaping, numeric/bool stringification) would be
/// substantial and easy to get subtly wrong. Asking nix to do it once here
/// and embedding the byte-for-byte result as a static companion file sidesteps
/// that entirely.
///
/// This does trigger a small, cheap auxiliary `<name>-env.drv` build (nix
/// computing environment bookkeeping, typically well under a second) — not
/// the real package's build, which still only happens in the generated
/// buck2 project. Returns `None` for derivations with no structured attrs at
/// all (the classic-`env` case), which don't need this.
pub fn structured_attrs_files(drv_path: &str) -> Result<Option<(String, String)>> {
    let mut cmd = nix_command();
    cmd.args(["print-dev-env", "--json", drv_path]);
    let value = run_nix_json(cmd, &format!("computing the structured-attrs environment for {drv_path}"))?;

    let Some(structured) = value.get("structuredAttrs").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let json_content = structured
        .get(".attrs.json")
        .and_then(|v| v.as_str())
        .with_context(|| format!("missing .attrs.json in `nix print-dev-env` output for {drv_path}"))?
        .to_string();
    let sh_content = structured
        .get(".attrs.sh")
        .and_then(|v| v.as_str())
        .with_context(|| format!("missing .attrs.sh in `nix print-dev-env` output for {drv_path}"))?
        .to_string();
    Ok(Some((json_content, sh_content)))
}

/// `builtins.placeholder "<output-name>"` — the token nixpkgs sometimes
/// substitutes for an output's real path in another attribute (classic
/// example: `prefix = placeholder "out"`, used so an autotools `--prefix`
/// doesn't bake a literal self-reference into the derivation's own hash).
/// It's a pure function of the output name alone, identical across every
/// derivation — confirmed empirically (`nix eval --raw --impure --expr
/// 'builtins.placeholder "out"'` returns the same string regardless of
/// which package's derivation it's evaluated for) — so this is cheap to
/// compute and worth memoizing by name at the call site (codegen.rs does).
///
/// Real nix rewrites every occurrence of these tokens — both misplaced
/// output directories and in-file byte content — back to the real path as
/// part of finishing a build. The generated buck2 project only replicates
/// the directory-relocation half (see nix-build.sh); a placeholder
/// referenced from *inside* file content (e.g. compiled into a binary) is a
/// known, narrower gap — see the README.
pub fn output_placeholder(output_name: &str) -> Result<String> {
    let expr = format!("builtins.placeholder {}", nix_string_literal(output_name));
    let mut cmd = nix_command();
    cmd.args(["eval", "--raw", "--impure", "--expr", &expr]);
    let output = cmd
        .output()
        .with_context(|| format!("failed to run `nix eval` for the '{output_name}' output placeholder"))?;
    if !output.status.success() {
        bail!(
            "`nix eval` failed computing the placeholder for output '{output_name}':\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Nix's own notion of "the" output for an attribute path — the
/// language-level `.outputName`, governed by `outputSpecified`/
/// `meta.outputsToInstall`/`outputBin` and falling back to the first
/// declared output, NOT simply "out". Confirmed live: `nixpkgs#curl` has
/// `outputs = [ "bin" "dev" "out" "man" "devdoc" "debug" ]` but
/// `.outputName == "bin"` (curl sets `outputBin = "bin"`) — the CLI binary
/// lives in "bin"; "out" holds only the shared library. Blindly preferring
/// "out" silently aliased the wrong output for any package overriding its
/// default this way.
///
/// Returns `None` (not an error) when the flake ref already pins an output
/// via the `^output` installable selector (e.g. `nixpkgs#curl^bin`) — that's
/// installable syntax, not a Nix-language attribute path, so `.outputName`
/// doesn't apply to it; the caller already has an explicit answer in that
/// case. Also returns `None` if the eval simply fails (e.g. the ref isn't a
/// derivation-shaped attribute at all) rather than treating that as fatal —
/// callers fall back to the old out-else-first-sorted heuristic.
pub fn default_output_name(flake_ref: &str) -> Result<Option<String>> {
    if flake_ref.contains('^') {
        return Ok(None);
    }
    let mut cmd = nix_command();
    cmd.args(["eval", "--raw", &format!("{flake_ref}.outputName")]);
    let output = cmd
        .output()
        .with_context(|| format!("failed to run `nix eval` for {flake_ref}.outputName"))?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).trim().to_string()))
}

/// JSON string escaping happens to be a valid subset of Nix string literal
/// escaping too (backslash, double-quote, and the common control-char
/// escapes) — reused here rather than hand-rolling Nix's own escaping rules
/// for what's realistically always a plain identifier-like output name.
fn nix_string_literal(s: &str) -> String {
    serde_json::to_string(s).expect("string serialization of &str cannot fail")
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
    #[serde(default)]
    builder: String,
    #[serde(default)]
    args: Vec<String>,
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

    /// The fetch parameters for a `builtin:fetchurl` derivation — nix's C++
    /// core handles these internally rather than invoking an external
    /// builder, so there's no `builder`/`args` to re-run; the generated
    /// buck2 project reimplements the fetch+verify itself from these fields
    /// instead (see codegen.rs). Fixed-output derivations of this shape use
    /// plain flat `env`, never `structuredAttrs`, so this doesn't need to
    /// consider that case. `None` for anything else, including for
    /// `builtin:fetchurl` derivations missing a url or hash (malformed, or a
    /// nix version encoding these fields differently than expected —
    /// treated as unsupported rather than guessed at).
    fn fetch_spec(&self) -> Option<FetchSpec> {
        if self.builder != "builtin:fetchurl" {
            return None;
        }
        let urls_raw = self.env.get("urls").or_else(|| self.env.get("url"))?;
        let urls: Vec<String> = urls_raw.split_whitespace().map(String::from).collect();
        if urls.is_empty() {
            return None;
        }
        let output_hash = self.env.get("outputHash")?;
        // nix sets outputHashAlgo to an *empty string* (not absent) when
        // the hash is self-describing instead — blank needs the same
        // fallback as missing.
        let (hash_algo, hash) = match self.env.get("outputHashAlgo").filter(|a| !a.is_empty()) {
            Some(algo) => (algo.clone(), output_hash.clone()),
            // Newer nix can fold the algorithm into a self-describing
            // "algo:hex" or "algo-base64" hash instead of a separate
            // outputHashAlgo field.
            None => match output_hash.split_once([':', '-']) {
                Some((algo, rest)) => (algo.to_string(), rest.to_string()),
                None => return None,
            },
        };
        let flag_set = |key: &str| self.env.get(key).is_some_and(|v| !v.is_empty());
        // "flat" (a plain byte-level hash of the fetched content) unless
        // told otherwise — nix's own default when outputHashMode is
        // unset. "recursive" means a NAR-serialized hash instead (which
        // encodes the executable bit, among other things — verified
        // empirically: chmod +x has to happen *before* hashing for a
        // recursive+executable fetch to match, not after).
        let recursive = self.env.get("outputHashMode").map(|m| m.as_str()) == Some("recursive");
        Some(FetchSpec {
            urls,
            hash_algo,
            hash,
            unpack: flag_set("unpack"),
            executable: flag_set("executable"),
            recursive,
        })
    }
}

/// The fetch parameters for a `builtin:fetchurl` derivation; see
/// `RawDerivation::fetch_spec`.
#[derive(Debug, Clone)]
pub struct FetchSpec {
    pub urls: Vec<String>,
    pub hash_algo: String,
    pub hash: String,
    pub unpack: bool,
    pub executable: bool,
    /// Whether outputHash is a NAR-serialized hash (of the whole
    /// file/tree, permissions included) rather than a flat byte hash.
    pub recursive: bool,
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
    /// Absolute path to the executable nix would invoke to build this
    /// derivation, or a `builtin:*` marker for derivations nix's own core
    /// handles internally (only `builtin:fetchurl` is reimplemented; see
    /// `fetch_spec`).
    pub builder: String,
    pub args: Vec<String>,
    /// This derivation's flat environment. For structured-attrs
    /// derivations this is mostly empty (real values live in
    /// `structured_attrs` instead) except for a handful of nix-internal
    /// vars.
    pub env: HashMap<String, String>,
    /// The raw `structuredAttrs` JSON blob, present on derivations built
    /// with `__structuredAttrs = true`. `None` for classic derivations.
    pub structured_attrs: Option<serde_json::Value>,
    /// Set only for `builtin:fetchurl` derivations.
    pub fetch_spec: Option<FetchSpec>,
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
    /// `inputDrvs` transitively, so this is a single call per root. Purely
    /// evaluation, same as `resolve_flake_output` — never builds anything.
    pub fn merge_recursive_closure(&mut self, drv_path: &str) -> Result<()> {
        let mut cmd = nix_command();
        cmd.args(["derivation", "show", "--recursive", drv_path]);
        let value = run_nix_json(cmd, &format!("reading the derivation closure of {drv_path}"))?;
        let value = unwrap_derivations_envelope(value);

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
            let fetch_spec = raw.fetch_spec();

            self.nodes.insert(
                this_drv_path,
                DerivationNode {
                    name: raw.name,
                    outputs,
                    build_inputs,
                    main_program,
                    builder: raw.builder,
                    args: raw.args,
                    env: raw.env,
                    structured_attrs: raw.structured_attrs,
                    fetch_spec,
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

    /// Force-realizes, via `nix build`, any not-yet-on-disk output of a
    /// derivation using a `builtin:*` builder other than `builtin:fetchurl`.
    /// Nix's other builtins (`builtin:fetchGit`, `builtin:buildenv`,
    /// `builtin:unpack-channel`, ...) are handled internally by nix's own
    /// C++ core rather than by invoking an external builder, so there's
    /// nothing for the generated buck2 project to re-run — these are
    /// pre-realized here at generation time instead, same as this function
    /// used to do for the whole closure before builds moved to buck2.
    /// `builtin:fetchurl` is excluded: the generated project reimplements
    /// that one itself (see codegen.rs).
    pub fn realize_unsupported_builtins(&self) -> Result<()> {
        let mut installables = Vec::new();
        for (drv_path, node) in &self.nodes {
            if !node.builder.starts_with("builtin:") || node.builder == "builtin:fetchurl" {
                continue;
            }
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
            "flake2buck: {} output(s) use a nix builtin builder that isn't `builtin:fetchurl` (the only one flake2buck reimplements); pre-building them via nix now...",
            installables.len()
        );
        let mut cmd = nix_command();
        cmd.args(["build", "--no-link"]).args(&installables);
        let status = cmd
            .status()
            .context("failed to run `nix build` while pre-building unsupported-builtin outputs")?;
        if !status.success() {
            bail!(
                "`nix build` failed while pre-building {} unsupported-builtin output(s)",
                installables.len()
            );
        }
        Ok(())
    }
}
