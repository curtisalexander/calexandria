//! Extensions: tools written as Python scripts and run with `uv run`.
//!
//! An extension is one `.py` file in `~/.calx/extensions`. Its uv inline
//! metadata block (`# /// script`) lists its Python dependencies, as uv
//! expects, and a `[tool.calx]` table there describes the tool, so calx learns
//! what the tool is without running anything:
//!
//! ```text
//! # /// script
//! # dependencies = ["duckdb>=1.3"]
//! #
//! # [tool.calx]
//! # name = "duckdb_query"
//! # description = "Run read-only SQL over data files."
//! # exposure = ["private", "untrusted"]   # trifecta legs: private, untrusted, egress
//! # ask = false                           # default true: ask before each call
//! # summary = "sql"                       # the argument shown for each call
//! #
//! # [tool.calx.parameters]                # a JSON Schema for the arguments
//! # type = "object"
//! # required = ["sql"]
//! # properties.sql = { type = "string" }
//! # ///
//! ```
//!
//! For each call, calx runs `uv run --quiet --script <file>` in the working
//! directory, through the [`Environment`], with the arguments as JSON on
//! stdin. What the script prints is the result; a nonzero exit is an error.
//!
//! Extensions load only from the calx home, never from a project: a file in a
//! cloned repository could otherwise plant a tool that runs whatever it likes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::environment::{Environment, Exit};
use crate::message::Exposure;
use crate::tools::{Tool, ToolSpec, truncate_middle};

const MAX_OUTPUT_BYTES: usize = 30_000;

/// Where extensions live: `~/.calx/extensions`.
pub fn dir() -> Result<PathBuf> {
    Ok(crate::calx_home()?.join("extensions"))
}

/// A tool described by an extension's `[tool.calx]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default)]
    pub exposure: Vec<Leg>,
    #[serde(default = "yes")]
    pub ask: bool,
    /// The argument shown as the call's one-line summary.
    pub summary: Option<String>,
    /// The string argument the user may rewrite when approving a call.
    pub editable: Option<String>,
    #[serde(default = "two_minutes")]
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Leg {
    Private,
    Untrusted,
    Egress,
}

fn yes() -> bool {
    true
}

fn two_minutes() -> u64 {
    120
}

impl Manifest {
    /// Reads the manifest from a script's inline metadata block.
    pub fn parse(script: &str) -> Result<Self> {
        let mut lines = script.lines();
        lines
            .find(|l| l.trim_end() == "# /// script")
            .context("no `# /// script` metadata block")?;
        let mut toml = String::new();
        for line in lines.by_ref() {
            let line = line.trim_end();
            if line == "# ///" {
                #[derive(Deserialize)]
                struct Meta {
                    tool: Option<ToolTable>,
                }
                #[derive(Deserialize)]
                struct ToolTable {
                    calx: Option<toml::Value>,
                }
                let meta: Meta = toml::from_str(&toml).context("invalid metadata")?;
                let calx = meta
                    .tool
                    .and_then(|t| t.calx)
                    .context("no [tool.calx] table in the metadata")?;
                let manifest: Manifest = calx.try_into().context("invalid [tool.calx] table")?;
                manifest.check()?;
                return Ok(manifest);
            }
            let Some(text) = line.strip_prefix('#') else {
                bail!("the metadata block has a line that is not a comment: {line}");
            };
            toml.push_str(text.strip_prefix(' ').unwrap_or(text));
            toml.push('\n');
        }
        bail!("the metadata block has no closing `# ///`")
    }

    fn check(&self) -> Result<()> {
        let mut chars = self.name.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        anyhow::ensure!(
            valid,
            "name `{}` must be lowercase letters, digits, and underscores, starting with a letter",
            self.name
        );
        anyhow::ensure!(
            self.parameters["type"] == "object",
            "parameters must be a JSON Schema with type = \"object\""
        );
        if let Some(field) = &self.editable {
            anyhow::ensure!(
                self.parameters["properties"][field]["type"] == "string",
                "editable names `{field}`, which is not a string parameter"
            );
        }
        Ok(())
    }

    pub fn exposure(&self) -> Exposure {
        Exposure {
            private: self.exposure.contains(&Leg::Private),
            untrusted: self.exposure.contains(&Leg::Untrusted),
            egress: self.exposure.contains(&Leg::Egress),
        }
    }
}

/// An extension found in the extensions directory, or why it could not load.
pub struct Found {
    pub path: PathBuf,
    pub manifest: Result<Manifest>,
}

/// Every `.py` file in `dir`, sorted by name. A missing directory has none.
pub fn scan(dir: &Path) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "py") && p.is_file())
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let manifest = std::fs::read_to_string(&path)
                .context("could not read it")
                .and_then(|s| Manifest::parse(&s));
            Found { path, manifest }
        })
        .collect()
}

/// The tools the extensions in `dir` provide, and a warning for each one
/// that could not load or whose name another tool already has.
pub fn load(
    dir: &Path,
    env: Arc<dyn Environment>,
    taken: &[&str],
) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    let mut names: Vec<String> = taken.iter().map(|s| s.to_string()).collect();
    let mut warnings = Vec::new();
    for found in scan(dir) {
        let file = found.path.display();
        match found.manifest {
            Err(e) => warnings.push(format!("skipped extension {file}: {e:#}")),
            Ok(m) if names.contains(&m.name) => warnings.push(format!(
                "skipped extension {file}: another tool is already named `{}`",
                m.name
            )),
            Ok(m) => {
                names.push(m.name.clone());
                tools.push(Arc::new(Extension {
                    // Tool names are `&'static str`; an extension loads once
                    // per run, so leaking its two short strings costs nothing.
                    name: m.name.clone().leak(),
                    editable: m.editable.clone().map(|f| &*f.leak()),
                    path: found.path,
                    manifest: m,
                    env: env.clone(),
                }));
            }
        }
    }
    (tools, warnings)
}

struct Extension {
    name: &'static str,
    editable: Option<&'static str>,
    path: PathBuf,
    manifest: Manifest,
    env: Arc<dyn Environment>,
}

impl Tool for Extension {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name,
            description: self.manifest.description.clone(),
            parameters: self.manifest.parameters.clone(),
        }
    }

    fn needs_approval(&self) -> bool {
        self.manifest.ask
    }

    fn summary(&self, args: &Value) -> String {
        match &self.manifest.summary {
            Some(field) => match &args[field] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
            None => args.to_string(),
        }
    }

    fn editable(&self) -> Option<&'static str> {
        self.editable
    }

    fn exposure(&self) -> Exposure {
        self.manifest.exposure()
    }

    fn run(&self, args: Value) -> Result<String> {
        let timeout = Duration::from_secs(self.manifest.timeout_seconds.max(1));
        let script = self.path.to_string_lossy();
        let result = self
            .env
            .run_program(
                "uv",
                &["run", "--quiet", "--script", &script],
                &args.to_string(),
                timeout,
            )
            .context("could not run uv, which runs extensions; is it on your PATH?")?;
        let output = truncate_middle(result.output.trim_end(), MAX_OUTPUT_BYTES);
        match result.exit {
            Exit::Code(0) => Ok(output),
            Exit::Code(code) => bail!("{output}\n[exit code {code}]"),
            Exit::Signal => bail!("{output}\n[killed by a signal]"),
            Exit::TimedOut => bail!("{output}\n[stopped after {} seconds]", timeout.as_secs()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = r#"#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["duckdb>=1.3"]
#
# [tool.calx]
# name = "duckdb_query"
# description = """Run SQL.
# Read-only."""
# exposure = ["private", "untrusted"]
# summary = "sql"
# editable = "sql"
#
# [tool.calx.parameters]
# type = "object"
# required = ["sql"]
# properties.sql = { type = "string" }
# properties.max_rows = { type = "integer" }
# ///
import sys
"#;

    #[test]
    fn reads_the_manifest_from_uv_metadata() {
        let m = Manifest::parse(SCRIPT).unwrap();
        assert_eq!(m.name, "duckdb_query");
        assert_eq!(m.description, "Run SQL.\nRead-only.");
        // Unlisted legs stay closed; `ask` defaults to asking.
        assert_eq!(
            m.exposure(),
            Exposure {
                private: true,
                untrusted: true,
                egress: false
            }
        );
        assert!(m.ask);
        assert_eq!(m.timeout_seconds, 120);
        assert_eq!(m.parameters["properties"]["max_rows"]["type"], "integer");
        assert_eq!(m.parameters["required"], serde_json::json!(["sql"]));
    }

    #[test]
    fn rejects_bad_manifests() {
        let with = |from: &str, to: &str| {
            assert_eq!(SCRIPT.matches(from).count(), 1, "{from}");
            Manifest::parse(&SCRIPT.replace(from, to))
                .unwrap_err()
                .to_string()
        };
        assert!(with("\"duckdb_query\"", "\"DuckDB query\"").contains("lowercase"));
        assert!(with("editable = \"sql\"", "editable = \"max_rows\"").contains("not a string"));
        assert!(with("\"untrusted\"]", "\"secret\"]").contains("invalid [tool.calx]"));
        assert!(with("summary =", "sumary =").contains("invalid [tool.calx]"));
        let other = SCRIPT.replace("tool.calx", "tool.other");
        assert!(
            Manifest::parse(&other)
                .unwrap_err()
                .to_string()
                .contains("no [tool.calx]")
        );
        assert!(with("# ///\nimport sys\n", "").contains("no closing"));
    }
}
