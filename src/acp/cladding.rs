//! Verify the v3 launch manifest before using its digest as trace provenance.
use anyhow::{ensure, Context, Result};
use serde::de::{self, MapAccess, Visitor};
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha384};
use std::{
    collections::BTreeMap,
    fmt::{self, Write},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    path::Path,
};

const MAX_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn load(dir: &Path) -> Result<Option<String>> {
    let path = dir.join("cladding.lock");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = match options.open(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => match fs::symlink_metadata(&path) {
            Err(missing) if missing.kind() == ErrorKind::NotFound => return Ok(None),
            _ => Err(e),
        },
        result => result,
    };
    file.map_err(anyhow::Error::from)
        .and_then(verify)
        .map(Some)
        .with_context(|| format!("invalid cladding.lock at {}", path.display()))
}

pub(super) fn bind(current: &mut Option<String>, found: Option<String>) -> Result<()> {
    if let Some(found) = found {
        if let Some(current) = current {
            ensure!(
                *current == found,
                "cladding.lock digest conflicts with the run trace"
            );
        } else {
            *current = Some(found);
        }
    }
    Ok(())
}

pub(super) fn valid_digest(value: &str) -> bool {
    value.len() == 96
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: String,
    generated_at: String,
    #[serde(rename = "manifest_sha384")]
    _manifest_sha384: String,
    roles: BTreeMap<String, Role>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Role {
    name: String,
    default_harness: String,
    #[serde(rename = "tool_policy")]
    _tool_policy: Policy,
    #[serde(rename = "stockade_profile")]
    _stockade_profile: String,
    #[serde(rename = "switchboard_tier")]
    _switchboard_tier: String,
    #[serde(default, rename = "description")]
    _description: String,
    #[serde(default, rename = "acp_args")]
    _acp_args: Vec<String>,
    #[serde(default, rename = "skills")]
    _skills: Vec<String>,
    #[serde(default, rename = "mcp_servers")]
    _mcp_servers: Vec<String>,
    #[serde(default, rename = "spindle_packs")]
    _spindle_packs: Vec<String>,
    #[serde(default, rename = "engram_namespaces")]
    _engram_namespaces: Vec<String>,
    soft_budget_usd: Option<f64>,
    #[serde(default, rename = "risk_tier")]
    _risk_tier: Risk,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Risk {
    #[default]
    Low,
    Elevated,
    Sensitive,
}

#[derive(Deserialize)]
struct Policy {
    #[serde(rename = "default")]
    _default: Action,
    #[serde(rename = "overrides")]
    _overrides: BTreeMap<String, Action>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Auto,
    Ask,
    Deny,
}

fn verify(file: File) -> Result<String> {
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "cladding.lock exceeds 4 MiB byte budget"
    );
    let mut document: Object = serde_json::from_slice(&bytes)?;
    let declared = document
        .0
        .remove("manifest_sha384")
        .context("missing manifest_sha384")?;
    let declared: String = serde_json::from_str(declared.get())?;
    ensure!(valid_digest(&declared), "invalid manifest_sha384");
    let mut canonical = String::new();
    write_object(document, &mut canonical, 0)?;
    let digest = format!("{:x}", Sha384::digest(canonical.as_bytes()));
    ensure!(
        digest == declared,
        "manifest_sha384 mismatch; regenerate cladding.lock"
    );
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(
        manifest.schema_version == "3.0",
        "expected schema_version 3.0"
    );
    chrono::DateTime::parse_from_rfc3339(&manifest.generated_at).context("invalid generated_at")?;
    ensure!(
        manifest.roles.len() <= 4096,
        "cladding.lock exceeds 4096 roles"
    );
    for (name, role) in manifest.roles {
        ensure!(
            name == role.name
                && (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b)),
            "invalid role key or name"
        );
        ensure!(
            matches!(
                role.default_harness.as_str(),
                "agy-acp" | "heddle-acp" | "codex"
            ),
            "invalid default_harness"
        );
        ensure!(
            role.soft_budget_usd.is_none_or(|n| n >= 0.0),
            "negative soft_budget_usd"
        );
    }
    Ok(digest)
}

struct Object(BTreeMap<String, Box<RawValue>>);

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueFields;
        impl<'de> Visitor<'de> for UniqueFields {
            type Value = Object;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object with unique fields")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Object, M::Error> {
                let mut fields = BTreeMap::new();
                while let Some((key, value)) = map.next_entry()? {
                    if fields.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate cladding.lock field"));
                    }
                }
                Ok(Object(fields))
            }
        }
        deserializer.deserialize_map(UniqueFields)
    }
}

fn write_object(object: Object, out: &mut String, depth: usize) -> Result<()> {
    out.push('{');
    for (i, (key, value)) in object.0.into_iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        write_string(&key, out)?;
        out.push(':');
        write_value(&value, out, depth + 1)?;
    }
    out.push('}');
    Ok(())
}

fn write_value(raw: &RawValue, out: &mut String, depth: usize) -> Result<()> {
    ensure!(depth <= 128, "cladding.lock exceeds 128 nesting levels");
    let text = raw.get();
    match text.as_bytes()[0] {
        b'{' => write_object(serde_json::from_str(text)?, out, depth)?,
        b'[' => {
            out.push('[');
            for (i, value) in serde_json::from_str::<Vec<Box<RawValue>>>(text)?
                .iter()
                .enumerate()
            {
                if i != 0 {
                    out.push(',');
                }
                write_value(value, out, depth + 1)?;
            }
            out.push(']');
        }
        b'"' => write_string(&serde_json::from_str::<String>(text)?, out)?,
        // Keep Cladding's numeric spellings (including Python's exponent format).
        _ => out.push_str(text),
    }
    Ok(())
}

fn write_string(value: &str, out: &mut String) -> Result<()> {
    for c in serde_json::to_string(value)?.chars() {
        if (' '..='~').contains(&c) {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(out, "\\u{unit:04x}")?;
            }
        }
    }
    Ok(())
}
