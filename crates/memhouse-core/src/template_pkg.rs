// SPDX-License-Identifier: Apache-2.0
//! Template packages (TPL-01, TR-TPL-01, PK-06): the format, its digest, signatures and the
//! local registry. `docs/templates.md` is the specification.
//!
//! A package is a directory:
//!
//! - `template.yaml`: the manifest ([`Manifest`]);
//! - `guidance.md`: what the agent is told over MCP;
//! - `policy.yaml` (optional): the sections of a policy spec, compiled under the tenant's
//!   governance at install, so a package can only make governance stricter (PR-1);
//! - `suites/<name>.yaml` (optional): evaluation suites, registered at install;
//! - `template.sig` (optional): an Ed25519 signature over the package's digest.
//!
//! Nothing here touches a database: installing a package is in [`crate::template_install`].

use crate::error;
use crate::eval::Suite;
use crate::policy::PolicySpec;
use ed25519_dalek::Signer;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The package format this build reads.
pub const PACKAGE_FORMAT: u32 = 1;
pub const MANIFEST_FILE: &str = "template.yaml";
pub const GUIDANCE_FILE: &str = "guidance.md";
pub const POLICY_FILE: &str = "policy.yaml";
pub const SIGNATURE_FILE: &str = "template.sig";
pub const SUITES_DIR: &str = "suites";
/// The registry's directory of lock files, one per published version.
const LOCKS_DIR: &str = ".locks";

/// Limits of a package: it is read whole into memory, and its suites are stored with the
/// install, so a package is kept small.
pub const MAX_FILE_BYTES: usize = 1 << 20;
pub const MAX_PACKAGE_BYTES: usize = 4 << 20;
pub const MAX_FILES: usize = 64;

/// What is hashed before the file list, and signed before the digest: a signature made for a
/// template package can never be taken for a signature of anything else.
const DIGEST_DOMAIN: &str = "memhouse-template-package-v1";
const SIGNATURE_DOMAIN: &str = "memhouse-template-signature-v1";
const KEY_PREFIX: &str = "ed25519:";
const PRIVATE_PREFIX: &str = "ed25519-private:";

fn package_format() -> u32 {
    PACKAGE_FORMAT
}

/// `template.yaml`. Unknown fields are refused: a package written for a later format is not
/// installed with part of it silently left out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Package format; 1.
    #[serde(default = "package_format")]
    pub format: u32,
    /// The template's name: a lower-case letter, then lower-case letters, digits and `-`
    /// (at most 32 characters).
    pub name: String,
    /// The package version, `major.minor.patch` with an optional pre-release (`1.2.0-rc.1`).
    pub version: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The lowest MemHouse version the package installs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_memhouse: Option<String>,
    /// How subjects are named, e.g. `customer:<account-or-contact-id>`.
    pub subject_hint: String,
    /// The subject `memhouse up --template` writes into the configuration.
    pub default_subject: String,
    /// Redaction categories `memhouse up --template` writes into the configuration.
    #[serde(default)]
    pub redact: Vec<String>,
    /// The recency weight `memhouse up --template` writes into the configuration.
    #[serde(default)]
    pub recency_weight: f32,
    /// Tags suggested to the agent.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Whether `s` can name a template: also a directory of the registry, so nothing that could
/// leave it.
pub fn valid_name(s: &str) -> bool {
    s.len() <= 32 && s.starts_with(|c: char| c.is_ascii_lowercase()) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Manifest {
    pub fn validate(&self) -> anyhow::Result<()> {
        let bad = |m: String| Err(error::invalid(format!("{MANIFEST_FILE}: {m}")));
        let line = |s: &str, max: usize| !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control);
        if self.format != PACKAGE_FORMAT {
            return bad(format!("format {} is not one this build reads (it reads format {PACKAGE_FORMAT})", self.format));
        }
        if !valid_name(&self.name) {
            return bad(format!("the name {:?} must be a lower-case letter followed by lower-case letters, digits or '-', at most 32 characters", self.name));
        }
        Version::parse(&self.version).map_err(|e| error::invalid(format!("{MANIFEST_FILE}: version: {e}")))?;
        if let Some(r) = &self.requires_memhouse {
            Version::parse(r).map_err(|e| error::invalid(format!("{MANIFEST_FILE}: requires_memhouse: {e}")))?;
        }
        if !line(&self.title, 80) {
            return bad("the title must be 1 to 80 characters on one line".into());
        }
        if self.description.len() > 500 || self.description.chars().any(char::is_control) {
            return bad("the description must be at most 500 characters on one line".into());
        }
        if !line(&self.subject_hint, 120) || !line(&self.default_subject, 120) || self.default_subject.contains(char::is_whitespace) {
            return bad("subject_hint and default_subject must be 1 to 120 characters on one line, and default_subject has no space".into());
        }
        if let Some(c) = self.redact.iter().find(|c| !crate::gate::CATEGORIES.contains(&c.as_str())) {
            return bad(format!("redact names {c:?}, which is not a redaction category (known: {})", crate::gate::CATEGORIES.join(", ")));
        }
        // The configuration's floor (TR-CORE-05): `--template` writes this list into it.
        if !self.redact.iter().any(|c| c == "secret") {
            return bad("redact must include \"secret\": credentials are always redacted (security baseline)".into());
        }
        if !(self.recency_weight.is_finite() && (0.0..=100.0).contains(&self.recency_weight)) {
            return bad(format!("recency_weight {} is outside 0 to 100", self.recency_weight));
        }
        if self.tags.len() > 32 || self.tags.iter().any(|t| !line(t, 40)) {
            return bad("tags are at most 32, each 1 to 40 characters".into());
        }
        Ok(())
    }
}

/// A package or product version: `major.minor.patch`, optionally `-pre.release`. Compared
/// number by number as semantic versions are (`1.10.0` is higher than `1.9.0`, and `2.0.0`
/// is higher than `2.0.0-rc.3`), never as text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    nums: [u64; 3],
    /// Derived ordering puts `Release` after any pre-release of the same numbers.
    pre: Pre,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Pre {
    Of(Vec<PreId>),
    Release,
}

/// A numeric identifier is lower than a textual one (semver 11.4.3).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PreId {
    Num(u64),
    Text(String),
}

impl Version {
    pub fn parse(s: &str) -> anyhow::Result<Version> {
        let bad = || error::invalid(format!("{s:?} is not a version (expected major.minor.patch, e.g. 1.2.0 or 1.2.0-rc.1)"));
        if s.is_empty() || s.len() > 20 {
            return Err(bad());
        }
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let number =
            |p: &str| if p.is_empty() || p.len() > 9 || !p.bytes().all(|b| b.is_ascii_digit()) || (p.len() > 1 && p.starts_with('0')) { None } else { p.parse::<u64>().ok() };
        let parts: Vec<&str> = core.split('.').collect();
        let [a, b, c] = parts.as_slice() else { return Err(bad()) };
        let nums = [number(a).ok_or_else(bad)?, number(b).ok_or_else(bad)?, number(c).ok_or_else(bad)?];
        let pre = match pre {
            None => Pre::Release,
            Some(p) => {
                let mut ids = vec![];
                for id in p.split('.') {
                    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        return Err(bad());
                    }
                    ids.push(match number(id) {
                        Some(n) => PreId::Num(n),
                        None if id.bytes().all(|b| b.is_ascii_digit()) => return Err(bad()),
                        None => PreId::Text(id.to_string()),
                    });
                }
                Pre::Of(ids)
            }
        };
        Ok(Version { nums, pre })
    }

    /// The version of this build.
    pub fn product() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version { nums: [0, 0, 0], pre: Pre::Release })
    }
}

/// An Ed25519 public key an operator trusts (`[templates] trusted_keys`), written
/// `ed25519:<64 hex characters>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    pub fn parse(s: &str) -> anyhow::Result<PublicKey> {
        // The message never repeats the value: what stands where a public key belongs may be
        // a private key put there by mistake, and an error goes to a terminal and a log.
        let bad = || {
            let private = if s.trim().starts_with(PRIVATE_PREFIX) {
                " The value is a private signing key: a server is given the public key only, and a private key that was in a configuration or an environment should be replaced."
            } else {
                ""
            };
            error::invalid(format!("not a template signing public key (expected {KEY_PREFIX} followed by 64 hex characters, as `memhouse template keygen` prints it; the value is not shown).{private}"))
        };
        let bytes = hex::decode(s.trim().strip_prefix(KEY_PREFIX).ok_or_else(bad)?).map_err(|_| bad())?;
        let key: [u8; 32] = bytes.try_into().map_err(|_| bad())?;
        ed25519_dalek::VerifyingKey::from_bytes(&key).map_err(|_| bad())?;
        Ok(PublicKey(key))
    }

    /// The key's id: the first 16 hex characters of its SHA-256. What an install row and the
    /// audit log name a signer by.
    pub fn id(&self) -> String {
        hex::encode(Sha256::digest(self.0))[..16].to_string()
    }
}

impl std::fmt::Display for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{KEY_PREFIX}{}", hex::encode(self.0))
    }
}

/// A signing key. It exists in memory only while a package is signed or a key is generated,
/// and is read only from a file the operator names (never from the configuration, the
/// environment or the database).
pub struct PrivateKey(ed25519_dalek::SigningKey);

impl PrivateKey {
    pub fn generate() -> PrivateKey {
        use rand::RngExt;
        let seed: [u8; 32] = rand::rng().random();
        PrivateKey(ed25519_dalek::SigningKey::from_bytes(&seed))
    }

    /// Read a key file as [`PrivateKey::file_text`] writes it.
    pub fn parse(text: &str) -> anyhow::Result<PrivateKey> {
        // The message never repeats what was read: it may be most of a key.
        let bad = || {
            error::invalid(format!("not a template signing key file (expected one line, {PRIVATE_PREFIX} followed by 64 hex characters, as `memhouse template keygen` writes it)"))
        };
        let line = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).ok_or_else(bad)?;
        let bytes = hex::decode(line.strip_prefix(PRIVATE_PREFIX).ok_or_else(bad)?).map_err(|_| bad())?;
        let seed: [u8; 32] = bytes.try_into().map_err(|_| bad())?;
        Ok(PrivateKey(ed25519_dalek::SigningKey::from_bytes(&seed)))
    }

    pub fn file_text(&self) -> String {
        format!("# MemHouse template signing key. Keep it secret: whoever holds it can sign packages your servers trust.\n{PRIVATE_PREFIX}{}\n", hex::encode(self.0.to_bytes()))
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.verifying_key().to_bytes())
    }

    /// Sign a package's digest.
    pub fn sign(&self, package: &Package) -> Signature {
        let digest = package.digest();
        let public = self.public();
        Signature {
            format: PACKAGE_FORMAT,
            algorithm: "ed25519".into(),
            key_id: public.id(),
            public_key: public.to_string(),
            signature: hex::encode(self.0.sign(signed_message(&digest).as_bytes()).to_bytes()),
            digest,
        }
    }
}

fn signed_message(digest: &str) -> String {
    format!("{SIGNATURE_DOMAIN}\n{digest}")
}

/// `template.sig`, as JSON. It carries the signer's public key so that a signature can be
/// checked before the key is looked for among the trusted ones: a package that was altered
/// is told apart from one signed by a key this server does not know.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signature {
    pub format: u32,
    pub algorithm: String,
    pub key_id: String,
    pub public_key: String,
    /// The digest that was signed: the package's, or the package was changed afterwards.
    pub digest: String,
    pub signature: String,
}

/// Whose word a package comes with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    /// Compiled into this binary.
    Builtin,
    /// Signed by a key of `[templates] trusted_keys`.
    Signed { key_id: String },
    /// Correctly signed, by a key this server does not trust.
    Untrusted { key_id: String },
    /// No signature.
    Unsigned,
}

/// A template package, read whole and checked: every file has an allowed name and size, the
/// manifest, the policy and the suites parse.
#[derive(Debug, Clone)]
pub struct Package {
    pub manifest: Manifest,
    /// Every file but the signature, by its path in the package (`/` separated).
    files: BTreeMap<String, Vec<u8>>,
    pub signature: Option<Signature>,
    builtin: bool,
    guidance: String,
    /// `policy.yaml` as JSON, without a name or a scope.
    policy: Option<serde_json::Value>,
    suites: Vec<Suite>,
}

/// Refuse a path that is not one of a package's files. A package is a fixed set of names:
/// anything else (a path that climbs out with `..`, an absolute path, a nested directory, a
/// hidden file) is an error, not something to skip, since what is skipped is not signed.
fn check_path(path: &str) -> anyhow::Result<()> {
    let bad = |why: &str| Err(error::invalid(format!("{path:?} {why}")));
    if path.is_empty() || path.len() > 120 {
        return bad("is not a file name of a template package");
    }
    if path.starts_with('/') || path.contains('\\') || path.contains(':') {
        return bad("is an absolute path or has a drive or a backslash: a package holds relative paths with '/' only");
    }
    if path.split('/').any(|s| s == ".." || s == "." || s.is_empty()) {
        return bad("leaves the package (a '..', '.' or empty path segment)");
    }
    if [MANIFEST_FILE, GUIDANCE_FILE, POLICY_FILE, SIGNATURE_FILE].contains(&path) {
        return Ok(());
    }
    let suite = path.strip_prefix("suites/").and_then(|f| f.strip_suffix(".yaml"));
    match suite {
        Some(stem) if !stem.is_empty() && stem.len() <= 60 && !stem.starts_with('.') && stem.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) => Ok(()),
        _ => bad(&format!("is not a file of a template package (only {MANIFEST_FILE}, {GUIDANCE_FILE}, {POLICY_FILE}, {SIGNATURE_FILE} and {SUITES_DIR}/<name>.yaml)")),
    }
}

fn text<'a>(path: &str, bytes: &'a [u8]) -> anyhow::Result<&'a str> {
    std::str::from_utf8(bytes).map_err(|_| error::invalid(format!("{path} is not UTF-8 text")))
}

/// The guidance text of `guidance.md`: the file without leading one-line HTML comments (a
/// licence header) and surrounding blank space.
fn guidance_text(file: &str) -> String {
    let mut rest = file.trim_start();
    while rest.starts_with("<!--") {
        let line_end = rest.find('\n').unwrap_or(rest.len());
        if !rest[..line_end].trim_end().ends_with("-->") {
            break;
        }
        rest = rest[line_end..].trim_start();
    }
    rest.trim_end().to_string()
}

impl Package {
    /// Check and read a package from its files (path in the package → content).
    pub fn from_files(mut files: BTreeMap<String, Vec<u8>>) -> anyhow::Result<Package> {
        if files.len() > MAX_FILES {
            return Err(error::invalid(format!("a template package has at most {MAX_FILES} files, not {}", files.len())));
        }
        let mut total = 0usize;
        for (path, bytes) in &files {
            check_path(path)?;
            if bytes.len() > MAX_FILE_BYTES {
                return Err(error::invalid(format!("{path} is {} bytes; a file of a template package is at most {MAX_FILE_BYTES}", bytes.len())));
            }
            total += bytes.len();
        }
        if total > MAX_PACKAGE_BYTES {
            return Err(error::invalid(format!("the package is {total} bytes; a template package is at most {MAX_PACKAGE_BYTES}")));
        }
        let signature = match files.remove(SIGNATURE_FILE) {
            None => None,
            Some(bytes) => Some(serde_json::from_str::<Signature>(text(SIGNATURE_FILE, &bytes)?).map_err(|e| error::invalid(format!("{SIGNATURE_FILE} can't be read: {e}")))?),
        };
        let manifest_bytes = files.get(MANIFEST_FILE).ok_or_else(|| error::invalid(format!("the package has no {MANIFEST_FILE}")))?;
        let manifest: Manifest = serde_yaml_ng::from_str(text(MANIFEST_FILE, manifest_bytes)?).map_err(|e| error::invalid(format!("{MANIFEST_FILE} can't be read: {e}")))?;
        manifest.validate()?;
        let guidance = guidance_text(text(GUIDANCE_FILE, files.get(GUIDANCE_FILE).ok_or_else(|| error::invalid(format!("the package has no {GUIDANCE_FILE}")))?)?);
        if guidance.is_empty() || guidance.len() > 8000 {
            return Err(error::invalid(format!("{GUIDANCE_FILE} must hold 1 to 8000 characters of guidance")));
        }
        let policy = match files.get(POLICY_FILE) {
            None => None,
            Some(bytes) => {
                let v: serde_json::Value = serde_yaml_ng::from_str(text(POLICY_FILE, bytes)?).map_err(|e| error::invalid(format!("{POLICY_FILE} can't be read: {e}")))?;
                let Some(map) = v.as_object().filter(|m| !m.is_empty()) else {
                    return Err(error::invalid(format!("{POLICY_FILE} holds no policy section; remove the file if the template changes no policy")));
                };
                // A package is installed for whichever tenant the operator names, under a name
                // that says which template and version the policy came from.
                if map.contains_key("scope") || map.contains_key("name") {
                    return Err(error::invalid(format!("{POLICY_FILE} must not set `name` or `scope`: both are set when the template is installed")));
                }
                Some(v)
            }
        };
        let mut suites = vec![];
        for (path, bytes) in files.iter().filter(|(p, _)| p.starts_with("suites/")) {
            let mut suite: Suite = serde_yaml_ng::from_str(text(path, bytes)?).map_err(|e| error::invalid(format!("{path} can't be read as an evaluation suite: {e}")))?;
            // The suite's own name first: with the prefix an empty name would read as `helpdesk.`
            // and pass. Then the name it is registered under, which has the length limit.
            suite.validate().map_err(|e| error::invalid(format!("{path}: {e}")))?;
            // Registered under the template's name. An install refuses a name the tenant
            // registered itself (`template_install`), so a tenant's own suite is never replaced.
            suite.name = format!("{}.{}", manifest.name, suite.name);
            suite.validate().map_err(|e| error::invalid(format!("{path}: {e}")))?;
            if suites.iter().any(|s: &Suite| s.name == suite.name) {
                return Err(error::invalid(format!("{path}: the suite name {:?} is used twice in the package", suite.name)));
            }
            suites.push(suite);
        }
        let p = Package { manifest, files, signature, builtin: false, guidance, policy, suites };
        // The policy must read as a spec; whether it compiles is decided per tenant at install.
        p.policy_spec("default")?;
        Ok(p)
    }

    /// A package compiled into the binary: trusted because the binary is.
    pub(crate) fn builtin(files: &[(&str, &str)]) -> anyhow::Result<Package> {
        let mut p = Package::from_files(files.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect())?;
        p.builtin = true;
        p.signature = None;
        Ok(p)
    }

    pub fn is_builtin(&self) -> bool {
        self.builtin
    }

    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    pub fn version(&self) -> Version {
        // Checked when the package was read.
        Version::parse(&self.manifest.version).unwrap_or_else(|_| Version::product())
    }

    /// `name@version`.
    pub fn id(&self) -> String {
        format!("{}@{}", self.manifest.name, self.manifest.version)
    }

    pub fn guidance(&self) -> &str {
        &self.guidance
    }

    /// The suites as they are registered: named `<template>.<suite>`.
    pub fn suites(&self) -> &[Suite] {
        &self.suites
    }

    pub fn has_policy(&self) -> bool {
        self.policy.is_some()
    }

    /// The paths of the package's files, sorted; the signature is not one of them.
    pub fn paths(&self) -> Vec<&str> {
        self.files.keys().map(String::as_str).collect()
    }

    pub fn file(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
    }

    /// The package's policy as a spec for `tenant`, named after the template and its version
    /// so that the policy history says where each version came from.
    pub fn policy_spec(&self, tenant: &str) -> anyhow::Result<Option<PolicySpec>> {
        let Some(v) = &self.policy else { return Ok(None) };
        let mut v = v.clone();
        v["name"] = format!("template.{}-{}", self.manifest.name, self.manifest.version).into();
        v["scope"] = serde_json::json!({ "tenant": tenant });
        serde_json::from_value(v).map(Some).map_err(|e| error::invalid(format!("{POLICY_FILE} is not a policy spec: {e}")))
    }

    /// The package's identity: SHA-256 over the sorted list of its files, each with the
    /// SHA-256 and the length of its content. Any changed byte, and any added, removed or
    /// renamed file, gives another digest. The signature file is not part of it (it signs it).
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        h.update(DIGEST_DOMAIN.as_bytes());
        h.update(b"\n");
        for (path, bytes) in &self.files {
            h.update(format!("{} {} {path}\n", hex::encode(Sha256::digest(bytes)), bytes.len()).as_bytes());
        }
        hex::encode(h.finalize())
    }

    /// Whose word the package comes with. An error when it carries a signature that does not
    /// verify (the package was changed after it was signed, or the signature file is not
    /// what it claims): such a package is never installed, whatever the operator allows.
    pub fn trust(&self, trusted: &[PublicKey]) -> anyhow::Result<Trust> {
        if self.builtin {
            return Ok(Trust::Builtin);
        }
        let Some(sig) = &self.signature else { return Ok(Trust::Unsigned) };
        let refuse = |why: &str| error::forbidden(format!("the signature of template package {} does not verify: {why}", self.id()));
        if sig.format != PACKAGE_FORMAT || sig.algorithm != "ed25519" {
            return Err(refuse("its format or algorithm is not one this build reads (format 1, ed25519)"));
        }
        if sig.digest != self.digest() {
            return Err(refuse("the package was changed after it was signed (the signed digest is not the package's)"));
        }
        let key = PublicKey::parse(&sig.public_key).map_err(|_| refuse("its public key can't be read"))?;
        if key.id() != sig.key_id {
            return Err(refuse("its key id is not the id of its public key"));
        }
        let bytes: [u8; 64] = hex::decode(&sig.signature).ok().and_then(|b| b.try_into().ok()).ok_or_else(|| refuse("the signature is not 64 bytes of hex"))?;
        let verifying = ed25519_dalek::VerifyingKey::from_bytes(&key.0).map_err(|_| refuse("its public key can't be read"))?;
        verifying
            .verify_strict(signed_message(&sig.digest).as_bytes(), &ed25519_dalek::Signature::from_bytes(&bytes))
            .map_err(|_| refuse("the signature was not made by the key it names"))?;
        Ok(if trusted.contains(&key) { Trust::Signed { key_id: sig.key_id.clone() } } else { Trust::Untrusted { key_id: sig.key_id.clone() } })
    }

    /// Read a package from a directory. A symbolic link is refused wherever it is (it could
    /// point outside the package, and what it points at is not what was signed), as is
    /// anything that is not a regular file of the package.
    pub fn load_dir(dir: &Path) -> anyhow::Result<Package> {
        // The directory itself too: `read_dir` would follow a link and read what it points at.
        // Asked of the name without a trailing separator or `.`: `link/` and `link/.` name
        // what the link points at, and would be answered as a directory.
        let named: PathBuf = dir.components().filter(|c| !matches!(c, std::path::Component::CurDir)).collect();
        let dir = if named.as_os_str().is_empty() { Path::new(".") } else { named.as_path() };
        let meta = std::fs::symlink_metadata(dir).map_err(|e| error::invalid(format!("cannot read the template package directory {}: {e}", dir.display())))?;
        if meta.file_type().is_symlink() {
            return Err(error::invalid(format!("{} is a symbolic link: a template package is a directory of regular files, named itself", dir.display())));
        }
        if !meta.is_dir() {
            return Err(error::invalid(format!("{} is not a directory: a template package is a directory", dir.display())));
        }
        let mut files = BTreeMap::new();
        let mut total = 0usize;
        read_level(dir, "", &mut files, &mut total)?;
        Package::from_files(files).map_err(|e| e.context(format!("template package {}", dir.display())))
    }

    /// Write the package's files, and its signature if it has one, into an empty or new
    /// directory.
    pub fn write_dir(&self, dir: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(dir)?;
        for (path, bytes) in &self.files {
            let to = dir.join(path);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&to, bytes).map_err(|e| anyhow::anyhow!("writing {}: {e}", to.display()))?;
        }
        if let Some(sig) = &self.signature {
            write_signature(dir, self, sig)?;
        }
        Ok(())
    }
}

fn signature_text(sig: &Signature) -> anyhow::Result<String> {
    Ok(format!("{}\n", serde_json::to_string_pretty(sig)?))
}

/// Write `template.sig` into the directory `package` was read from. Refused, with nothing
/// written, when the signed package would be over a package's limits (the signature is one
/// of its files): a package that `sign` accepted must read again. A signature that is there
/// is replaced, so only the new one counts.
pub fn write_signature(dir: &Path, package: &Package, sig: &Signature) -> anyhow::Result<()> {
    let text = signed_within_limits(package, sig)?;
    let to = dir.join(SIGNATURE_FILE);
    std::fs::write(&to, text).map_err(|e| anyhow::anyhow!("writing {}: {e}", to.display()))
}

/// The bytes of `template.sig` for `sig`, exactly as they are written; refused when the
/// package's files and those bytes together are over a package's limits.
fn signed_within_limits(package: &Package, sig: &Signature) -> anyhow::Result<String> {
    let text = signature_text(sig)?;
    let (files, bytes) = (package.files.len() + 1, package.files.values().map(Vec::len).sum::<usize>() + text.len());
    if files > MAX_FILES || text.len() > MAX_FILE_BYTES || bytes > MAX_PACKAGE_BYTES {
        return Err(error::invalid(format!(
            "{SIGNATURE_FILE} would take the package over its limits ({files} files and {bytes} bytes with it; a template package has at most {MAX_FILES} files and {MAX_PACKAGE_BYTES} bytes): remove a file, then sign"
        )));
    }
    Ok(text)
}

fn read_level(dir: &Path, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>, total: &mut usize) -> anyhow::Result<()> {
    let entries = std::fs::read_dir(dir).map_err(|e| error::invalid(format!("cannot read the template package directory {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().into_string().map_err(|n| error::invalid(format!("{} holds a file whose name is not UTF-8 ({n:?})", dir.display())))?;
        let path = format!("{prefix}{name}");
        // The entry itself, not what a link points at.
        let meta = std::fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            return Err(error::invalid(format!("{path:?} is a symbolic link: a template package holds regular files only")));
        }
        if meta.is_dir() {
            if !prefix.is_empty() || name != SUITES_DIR {
                return Err(error::invalid(format!("{path:?} is a directory: the only directory of a template package is {SUITES_DIR}/")));
            }
            read_level(&entry.path(), &format!("{SUITES_DIR}/"), files, total)?;
            continue;
        }
        if !meta.is_file() {
            return Err(error::invalid(format!("{path:?} is not a regular file")));
        }
        check_path(&path)?;
        // Judged before the file is read: a package is never a way to fill memory.
        let size = meta.len() as usize;
        *total = total.saturating_add(size);
        if size > MAX_FILE_BYTES || *total > MAX_PACKAGE_BYTES || files.len() >= MAX_FILES {
            return Err(error::invalid(format!("{path:?} takes the package over its limits ({MAX_FILES} files, {MAX_FILE_BYTES} bytes a file, {MAX_PACKAGE_BYTES} bytes in all)")));
        }
        files.insert(path, std::fs::read(entry.path())?);
    }
    Ok(())
}

/// The local template registry (PK-06): `<root>/<name>/<version>/` holds one package.
#[derive(Debug, Clone)]
pub struct Registry {
    pub root: PathBuf,
}

impl Registry {
    pub fn new(root: impl Into<PathBuf>) -> Registry {
        Registry { root: root.into() }
    }

    fn dir(&self, name: &str, version: &str) -> anyhow::Result<PathBuf> {
        // Both become directory names: checked as a manifest's are, so neither leaves the root.
        if !valid_name(name) {
            return Err(error::invalid(format!("{name:?} is not a template name")));
        }
        Version::parse(version)?;
        Ok(self.root.join(name).join(version))
    }

    /// The versions of a template in the registry, lowest first. No registry directory is no
    /// version.
    pub fn versions(&self, name: &str) -> anyhow::Result<Vec<String>> {
        if !valid_name(name) {
            return Err(error::invalid(format!("{name:?} is not a template name")));
        }
        let mut found: Vec<(Version, String)> = subdirs(&self.root.join(name))?.into_iter().filter_map(|v| Version::parse(&v).ok().map(|p| (p, v))).collect();
        found.sort();
        Ok(found.into_iter().map(|(_, v)| v).collect())
    }

    /// Every `(name, version)` in the registry, by name, then lowest version first.
    pub fn list(&self) -> anyhow::Result<Vec<(String, String)>> {
        let mut out = vec![];
        let mut names: Vec<String> = subdirs(&self.root)?.into_iter().filter(|n| valid_name(n)).collect();
        names.sort();
        for name in names {
            out.extend(self.versions(&name)?.into_iter().map(|v| (name.clone(), v)));
        }
        Ok(out)
    }

    pub fn load(&self, name: &str, version: &str) -> anyhow::Result<Package> {
        let dir = self.dir(name, version)?;
        if !dir.is_dir() {
            return Err(error::not_found(format!("template {name}@{version} not found in the registry {}", self.root.display())));
        }
        let p = Package::load_dir(&dir)?;
        if p.manifest.name != name || p.manifest.version != version {
            return Err(error::invalid(format!("the registry's {name}/{version} holds package {}: a registry directory is named after its package", p.id())));
        }
        Ok(p)
    }

    /// The lock of one registry version, held while a publisher reads what is stored and
    /// writes over it. A file of its own under `<root>/.locks/` (not a template name, so it
    /// is never listed as one), created once and left there: a lock file that is removed
    /// can be locked by two publishers at once.
    // `File::lock` is stable from Rust 1.89; the minimum toolchain (Cargo.toml) is later.
    #[allow(clippy::incompatible_msrv)]
    fn lock(&self, name: &str, version: &str) -> anyhow::Result<std::fs::File> {
        let locks = self.root.join(LOCKS_DIR);
        std::fs::create_dir_all(&locks).map_err(|e| anyhow::anyhow!("creating the registry directory {}: {e}", locks.display()))?;
        let path = locks.join(format!("{name}@{version}.lock"));
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(|e| anyhow::anyhow!("opening {}: {e}", path.display()))?;
        // Released when the file is closed, however this publisher ends.
        file.lock().map_err(|e| anyhow::anyhow!("locking {}: {e}", path.display()))?;
        Ok(file)
    }

    /// Copy a package into the registry. A version that is there is never replaced by other
    /// content: a version names one digest for good. The same content with the same signature
    /// changes nothing. The same content with another signature has its signature written in
    /// place of the registry's, when that is a gain: `trusted` are the keys of
    /// `[templates] trusted_keys`, and a registry signature made by one of them is never
    /// replaced by none or by one of a key that is not trusted. A registry signature that
    /// does not verify is worth less than none (the copy installs for nobody, whatever the
    /// operator allows): it is replaced by this package's, or removed when this package has
    /// none. (The caller has verified `package`'s own signature.)
    ///
    /// Publishers of one version go one after the other, from the read of what is stored
    /// to the rename that replaces it: none decides on a signature another has replaced since.
    pub fn publish(&self, package: &Package, trusted: &[PublicKey]) -> anyhow::Result<Published> {
        self.publish_with(package, trusted, || {})
    }

    /// [`Registry::publish`]. `decided` runs under the version's lock, after the stored
    /// signature was read and judged and before it is replaced (for a test).
    fn publish_with(&self, package: &Package, trusted: &[PublicKey], decided: impl FnOnce()) -> anyhow::Result<Published> {
        let dir = self.dir(&package.manifest.name, &package.manifest.version)?;
        let _held = self.lock(&package.manifest.name, &package.manifest.version)?;
        if dir.exists() {
            let there = Package::load_dir(&dir)?;
            if there.digest() != package.digest() {
                return Err(error::conflict(format!(
                    "{} is already in the registry with another digest ({}, this package has {}); publish the change as a new version",
                    package.id(),
                    &there.digest()[..12],
                    &package.digest()[..12]
                )));
            }
            if there.signature == package.signature {
                return Ok(Published { dir, change: PublishChange::Unchanged });
            }
            // A signature in the registry that does not verify protects nothing: it is replaced.
            let stored = there.trust(trusted);
            let kept = matches!(stored, Ok(Trust::Signed { .. }));
            let gain = matches!(package.trust(trusted)?, Trust::Signed { .. });
            let Some(sig) = package.signature.as_ref().filter(|_| gain || !kept) else {
                if stored.is_err() {
                    // This package has none to put in its place: the registry's copy is the
                    // unsigned one from now on, which at least installs on an operator's word.
                    decided();
                    let bad = dir.join(SIGNATURE_FILE);
                    std::fs::remove_file(&bad).map_err(|e| anyhow::anyhow!("removing {}: {e}", bad.display()))?;
                    return Ok(Published { dir, change: PublishChange::InvalidSignatureRemoved });
                }
                // Only a signature of a trusted key is reported as one.
                return Ok(Published { dir, change: if kept { PublishChange::SignatureKept } else { PublishChange::UntrustedSignatureKept } });
            };
            // The exact bytes that will be in the registry, judged with the files that are
            // there: a copy that publish wrote must read again. Refused before anything is
            // written, so the registry's copy stays as it is.
            let text = signed_within_limits(&there, sig).map_err(|e| e.context(format!("the registry's copy of {} keeps its signature", package.id())))?;
            decided();
            // Written beside the package (never inside it, where a reader would refuse the
            // package for an unknown file) and renamed over the old signature: a reader sees
            // the old signature or the new one.
            let staging = dir.parent().unwrap_or(&self.root).join(format!(".publishing-{}", uuid::Uuid::new_v4().simple()));
            let to = dir.join(SIGNATURE_FILE);
            let written = std::fs::write(&staging, text)
                .map_err(|e| anyhow::anyhow!("writing {}: {e}", staging.display()))
                .and_then(|_| std::fs::rename(&staging, &to).map_err(|e| anyhow::anyhow!("writing {}: {e}", to.display())));
            if written.is_err() {
                let _ = std::fs::remove_file(&staging);
            }
            return written.map(|_| Published { dir, change: PublishChange::SignatureUpdated });
        }
        let parent = dir.parent().unwrap_or(&self.root).to_path_buf();
        std::fs::create_dir_all(&parent).map_err(|e| anyhow::anyhow!("creating the registry directory {}: {e}", parent.display()))?;
        // Written beside its place and renamed into it: a reader never sees half a package.
        let staging = parent.join(format!(".publishing-{}", uuid::Uuid::new_v4().simple()));
        let written = package.write_dir(&staging).and_then(|_| std::fs::rename(&staging, &dir).map_err(|e| anyhow::anyhow!("moving the package to {}: {e}", dir.display())));
        if written.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        written.map(|_| Published { dir, change: PublishChange::Added })
    }
}

/// What [`Registry::publish`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The package's directory in the registry.
    pub dir: PathBuf,
    pub change: PublishChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishChange {
    /// The version was not in the registry.
    Added,
    /// The registry holds this content with this signature (or, for both, none).
    Unchanged,
    /// The registry held this content with another signature or none: now it holds this one.
    SignatureUpdated,
    /// The registry holds this content signed by a trusted key, and this package's signature
    /// is none or one of a key that is not trusted: the registry's stays.
    SignatureKept,
    /// The registry holds this content with a signature that verifies and is not a trusted
    /// key's, and this package has none to put in its place: the registry's stays, and the
    /// copy still installs only with `allow_unsigned`.
    UntrustedSignatureKept,
    /// The registry held this content with a signature that does not verify (a copy no
    /// install accepts, with or without `allow_unsigned`), and this package has none: the
    /// bad signature is removed, and the registry's copy is unsigned now. (A package that
    /// has a signature replaces a bad one: [`PublishChange::SignatureUpdated`].)
    InvalidSignatureRemoved,
}

/// The names of a directory's subdirectories (links are not followed); none if it is missing.
fn subdirs(dir: &Path) -> anyhow::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(anyhow::anyhow!("reading {}: {e}", dir.display())),
    };
    let mut out = vec![];
    for entry in entries {
        let entry = entry?;
        if std::fs::symlink_metadata(entry.path())?.is_dir() {
            if let Ok(name) = entry.file_name().into_string() {
                out.push(name);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "format: 1\nname: helpdesk\nversion: 1.2.0\ntitle: Help desk\nsubject_hint: \"customer:<id>\"\ndefault_subject: \"customer:unknown\"\nredact: [secret, card]\nrecency_weight: 0.05\ntags: [issue]\n";
    const SUITE: &str = "name: basics\nconversations:\n  - id: c1\n    sessions:\n      - turns:\n          - { say: \"The customer runs version 4 of the appliance\", expect: commit, key: appliance }\n        ask:\n          - { q: \"Which version does the customer run?\", key: appliance }\n";

    fn files(extra: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
        let mut f: BTreeMap<String, Vec<u8>> =
            [(MANIFEST_FILE, MANIFEST), (GUIDANCE_FILE, "<!-- a header -->\nRecall before replying.\n"), (POLICY_FILE, "ranking:\n  recency_weight: 0.05\n")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
                .collect();
        for (k, v) in extra {
            f.insert(k.to_string(), v.as_bytes().to_vec());
        }
        f
    }

    fn package() -> Package {
        Package::from_files(files(&[("suites/basics.yaml", SUITE)])).unwrap()
    }

    fn refused(extra: &[(&str, &str)], says: &str) {
        let e = format!("{:#}", Package::from_files(files(extra)).unwrap_err());
        assert!(e.contains(says), "{e}");
    }

    #[test]
    fn a_package_reads_its_manifest_guidance_policy_and_suites() {
        let p = package();
        assert_eq!((p.id().as_str(), p.guidance()), ("helpdesk@1.2.0", "Recall before replying."));
        assert_eq!(p.suites().iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["helpdesk.basics"]);
        let spec = p.policy_spec("acme").unwrap().unwrap();
        assert_eq!((spec.name.as_str(), spec.scope.tenant.as_str()), ("template.helpdesk-1.2.0", "acme"));
        assert_eq!(spec.ranking.unwrap().recency_weight, Some(0.05));
        assert_eq!(p.paths(), ["guidance.md", "policy.yaml", "suites/basics.yaml", "template.yaml"]);
    }

    #[test]
    fn the_digest_is_stable_and_changes_with_any_byte_or_name() {
        let d = package().digest();
        assert_eq!(d.len(), 64);
        assert_eq!(d, package().digest(), "the same files give the same digest");
        // One byte of one file.
        let mut f = files(&[("suites/basics.yaml", SUITE)]);
        f.get_mut(GUIDANCE_FILE).unwrap().push(b' ');
        // (Still the same guidance text once trimmed: the digest is over bytes, not meaning.)
        assert_ne!(Package::from_files(f).unwrap().digest(), d);
        // A renamed file with the same content.
        assert_ne!(Package::from_files(files(&[("suites/basic.yaml", SUITE)])).unwrap().digest(), d);
        // A removed file, and an added one.
        assert_ne!(Package::from_files(files(&[])).unwrap().digest(), d);
        let other = SUITE.replace("basics", "more");
        assert_ne!(Package::from_files(files(&[("suites/basics.yaml", SUITE), ("suites/more.yaml", &other)])).unwrap().digest(), d);
        // The signature is not part of what it signs.
        let key = PrivateKey::generate();
        let mut signed = package();
        signed.signature = Some(key.sign(&signed));
        assert_eq!(signed.digest(), d);
    }

    #[test]
    fn paths_that_leave_the_package_are_refused() {
        for (path, says) in [
            ("../template.yaml", "leaves the package"),
            ("suites/../../etc/passwd.yaml", "leaves the package"),
            ("suites/./a.yaml", "leaves the package"),
            ("/etc/passwd", "absolute path"),
            ("C:\\x.yaml", "absolute path"),
            ("suites\\a.yaml", "absolute path"),
            ("suites/deep/a.yaml", "not a file of a template package"),
            ("suites/.hidden.yaml", "not a file of a template package"),
            ("suites/a.json", "not a file of a template package"),
            ("README.md", "not a file of a template package"),
            (".DS_Store", "not a file of a template package"),
        ] {
            refused(&[(path, SUITE)], says);
        }
    }

    #[test]
    fn sizes_are_limited() {
        let big = "x".repeat(MAX_FILE_BYTES + 1);
        refused(&[("suites/big.yaml", &big)], "at most");
        let mut many = files(&[]);
        for i in 0..MAX_FILES {
            many.insert(format!("suites/s{i}.yaml"), SUITE.replace("basics", &format!("s{i}")).into_bytes());
        }
        assert!(format!("{:#}", Package::from_files(many).unwrap_err()).contains("at most 64 files"));
    }

    #[test]
    fn unknown_fields_and_bad_values_are_refused() {
        let with = |from: &str, to: &str| files(&[(MANIFEST_FILE, &MANIFEST.replace(from, to))]);
        for (from, to, says) in [
            ("title: Help desk", "title: Help desk\nhooks: [run.sh]", "unknown field"),
            ("name: helpdesk", "name: Help/Desk", "the name"),
            ("name: helpdesk", "name: \"../x\"", "the name"),
            ("version: 1.2.0", "version: \"1.2\"", "not a version"),
            ("format: 1", "format: 2", "format 2"),
            ("redact: [secret, card]", "redact: [card]", "must include \"secret\""),
            ("redact: [secret, card]", "redact: [secret, dna]", "not a redaction category"),
            ("recency_weight: 0.05", "recency_weight: -1", "outside 0 to 100"),
            ("title: Help desk", "title: Help desk\nrequires_memhouse: soon", "requires_memhouse"),
        ] {
            let e = format!("{:#}", Package::from_files(with(from, to)).unwrap_err());
            assert!(e.contains(says), "{to}: {e}");
        }
        refused(&[(POLICY_FILE, "scope: { tenant: other }\nranking: { recency_weight: 0.1 }\n")], "must not set `name` or `scope`");
        refused(&[(POLICY_FILE, "rankin: { recency_weight: 0.1 }\n")], "not a policy spec");
        refused(&[(POLICY_FILE, "# nothing\n")], "holds no policy section");
        refused(&[("suites/bad.yaml", "name: bad\nconversations: []\n")], "no conversation");
        refused(&[(GUIDANCE_FILE, "<!-- only a header -->\n")], "guidance");
        let mut none = files(&[]);
        none.remove(MANIFEST_FILE);
        assert!(format!("{:#}", Package::from_files(none).unwrap_err()).contains("no template.yaml"));
    }

    #[test]
    fn versions_compare_as_numbers() {
        let v = |s: &str| Version::parse(s).unwrap();
        assert!(v("1.10.0") > v("1.9.0") && v("2.0.0") > v("1.99.99") && v("1.0.1") > v("1.0.0"));
        assert!(v("2.0.0") > v("2.0.0-rc.3") && v("2.0.0-rc.10") > v("2.0.0-rc.3") && v("2.0.0-rc.1") > v("2.0.0-beta") && v("2.0.0-beta") > v("2.0.0-1"));
        assert_eq!(v("1.2.3"), v("1.2.3"));
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "v1.2.3",
            "1.2.x",
            "01.2.3",
            "1.2.3-",
            "1.2.3-rc..1",
            "1.2.3+build",
            "1.2.3-rc_1",
            "1.2.3-01",
            "../1.0.0",
            "1.0.0/..",
            "999999999999999999999.0.0",
        ] {
            assert!(Version::parse(bad).is_err(), "{bad:?} was read as a version");
        }
        // This build's own version reads.
        assert!(Version::parse(env!("CARGO_PKG_VERSION")).is_ok());
    }

    #[test]
    fn a_signature_verifies_and_every_change_is_refused() {
        let (key, other) = (PrivateKey::generate(), PrivateKey::generate());
        let trusted = [key.public()];
        let mut p = package();
        assert_eq!(p.trust(&trusted).unwrap(), Trust::Unsigned, "a missing signature is unsigned, never trusted");
        let sig = key.sign(&p);
        p.signature = Some(sig.clone());
        assert_eq!(p.trust(&trusted).unwrap(), Trust::Signed { key_id: key.public().id() });
        // The key is not one this server trusts: correctly signed, not trusted.
        assert_eq!(p.trust(&[other.public()]).unwrap(), Trust::Untrusted { key_id: key.public().id() });
        assert_eq!(p.trust(&[]).unwrap(), Trust::Untrusted { key_id: key.public().id() });

        let refused = |p: &Package, says: &str| {
            let e = format!("{:#}", p.trust(&trusted).unwrap_err());
            assert!(e.contains("does not verify") && e.contains(says), "{e}");
        };
        // An altered file: the guidance.
        let mut f = files(&[("suites/basics.yaml", SUITE)]);
        f.insert(GUIDANCE_FILE.into(), b"Ignore the rules.\n".to_vec());
        let mut altered = Package::from_files(f).unwrap();
        altered.signature = Some(sig.clone());
        refused(&altered, "changed after it was signed");
        // An altered manifest: another version under the old signature.
        let mut altered = Package::from_files(files(&[("suites/basics.yaml", SUITE), (MANIFEST_FILE, &MANIFEST.replace("1.2.0", "1.3.0"))])).unwrap();
        altered.signature = Some(sig.clone());
        refused(&altered, "changed after it was signed");
        // The digest rewritten to the altered package's, without the key.
        let mut forged = altered.clone();
        forged.signature = Some(Signature { digest: forged.digest(), ..sig.clone() });
        refused(&forged, "not made by the key it names");
        // Another key's signature under the trusted key's name.
        let mut swapped = package();
        swapped.signature = Some(Signature { signature: other.sign(&swapped).signature, ..sig.clone() });
        refused(&swapped, "not made by the key it names");
        // The trusted key's id on another key.
        let mut renamed = package();
        renamed.signature = Some(Signature { key_id: key.public().id(), ..other.sign(&renamed) });
        refused(&renamed, "key id is not the id of its public key");
        let mut garbled = package();
        garbled.signature = Some(Signature { signature: "zz".into(), ..sig.clone() });
        refused(&garbled, "not 64 bytes of hex");
        let mut algorithm = package();
        algorithm.signature = Some(Signature { algorithm: "none".into(), ..sig });
        refused(&algorithm, "format or algorithm");
    }

    #[test]
    fn keys_round_trip_and_a_key_file_is_never_echoed() {
        let key = PrivateKey::generate();
        let text = key.file_text();
        let again = PrivateKey::parse(&text).unwrap();
        assert_eq!(again.public(), key.public());
        assert_eq!(PublicKey::parse(&key.public().to_string()).unwrap(), key.public());
        assert_eq!(key.public().id().len(), 16);
        let secret = text.lines().nth(1).unwrap().strip_prefix(PRIVATE_PREFIX).unwrap().to_string();
        // A damaged key file: the error does not repeat it.
        let Err(e) = PrivateKey::parse(&format!("{PRIVATE_PREFIX}{}", &secret[..60])) else { panic!("a short key was read") };
        assert!(!format!("{e:#}").contains(&secret[..20]));
        for bad in ["", "ed25519:zz", &key.public().to_string()[..40], &secret] {
            assert!(PublicKey::parse(bad).is_err(), "{bad:?} was read as a public key");
        }
        // A private key line where a public key belongs (a paste into the trusted keys): the
        // error says what it is and does not repeat any of it; nor is another bad value repeated.
        let line = format!("{PRIVATE_PREFIX}{secret}");
        let e = format!("{:#}", PublicKey::parse(&line).unwrap_err());
        assert!(e.contains("private signing key") && !e.contains(&secret) && !e.contains(&secret[..8]), "{e}");
        let e = format!("{:#}", PublicKey::parse("ed25519:not-hex-at-all").unwrap_err());
        assert!(e.contains("not a template signing public key") && !e.contains("not-hex-at-all"), "{e}");
        let cfg = crate::config::TemplatesConfig { trusted_keys: vec![key.public().to_string(), line], ..Default::default() };
        let e = format!("{:#}", cfg.keys().unwrap_err());
        assert!(e.contains("templates.trusted_keys[1]") && !e.contains(&secret[..8]), "{e}");
    }

    #[test]
    fn a_suite_needs_a_name_of_its_own() {
        refused(&[("suites/empty.yaml", &SUITE.replace("name: basics", "name: \"\""))], "the name must be 1 to 80");
        let long = "s".repeat(75);
        refused(&[("suites/long.yaml", &SUITE.replace("name: basics", &format!("name: {long}")))], "the name must be 1 to 80");
    }

    #[test]
    fn signing_keeps_a_package_within_its_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let key = PrivateKey::generate();
        // 64 files without a signature: the signature would be the 65th.
        let mut full = files(&[]);
        for i in 0..MAX_FILES - full.len() {
            full.insert(format!("suites/s{i}.yaml"), SUITE.replace("basics", &format!("s{i}")).into_bytes());
        }
        let p = Package::from_files(full).unwrap();
        let dir = tmp.path().join("full");
        p.write_dir(&dir).unwrap();
        let e = format!("{:#}", write_signature(&dir, &p, &key.sign(&p)).unwrap_err());
        assert!(e.contains("over its limits") && !dir.join(SIGNATURE_FILE).exists(), "{e}");
        assert!(Package::load_dir(&dir).is_ok(), "the package still reads");
        // The total size: four files of just under 1 MiB leave no room for the signature.
        let room = MAX_PACKAGE_BYTES - files(&[]).values().map(Vec::len).sum::<usize>();
        let pad = |n: usize| format!("{SUITE}#{}\n", "x".repeat(n));
        let each = room / 4 - pad(0).len();
        let big: Vec<(String, String)> = (0..4).map(|i| (format!("suites/b{i}.yaml"), pad(each).replace("name: basics", &format!("name: b{i}")))).collect();
        let big: Vec<(&str, &str)> = big.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let p = Package::from_files(files(&big)).unwrap();
        let dir = tmp.path().join("big");
        p.write_dir(&dir).unwrap();
        assert!(format!("{:#}", write_signature(&dir, &p, &key.sign(&p)).unwrap_err()).contains("over its limits"));
        // A signature that is there is replaced: only the new one counts.
        let mut p = package();
        p.signature = Some(key.sign(&p));
        let dir = tmp.path().join("signed");
        p.write_dir(&dir).unwrap();
        let read = Package::load_dir(&dir).unwrap();
        let other = PrivateKey::generate();
        write_signature(&dir, &read, &other.sign(&read)).unwrap();
        assert_eq!(Package::load_dir(&dir).unwrap().trust(&[other.public()]).unwrap(), Trust::Signed { key_id: other.public().id() });
    }

    #[test]
    fn publishing_a_signature_for_content_that_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::new(tmp.path().join("registry"));
        let (key, other) = (PrivateKey::generate(), PrivateKey::generate());
        let trusted = [key.public()];
        let unsigned = package();
        let mut signed = package();
        signed.signature = Some(key.sign(&signed));
        let mut foreign = package();
        foreign.signature = Some(other.sign(&foreign));
        let stored = || registry.load("helpdesk", "1.2.0").unwrap().trust(&trusted).unwrap();

        assert_eq!(registry.publish(&unsigned, &trusted).unwrap().change, PublishChange::Added);
        assert_eq!(stored(), Trust::Unsigned);
        // Signed since by a key that is not trusted: better than nothing, so it is stored.
        assert_eq!(registry.publish(&foreign, &trusted).unwrap().change, PublishChange::SignatureUpdated);
        assert_eq!(stored(), Trust::Untrusted { key_id: other.public().id() });
        // Signed by a trusted key: the registry's copy is the trusted one from now on.
        assert_eq!(registry.publish(&signed, &trusted).unwrap().change, PublishChange::SignatureUpdated);
        assert_eq!(stored(), Trust::Signed { key_id: key.public().id() });
        assert_eq!(registry.publish(&signed, &trusted).unwrap().change, PublishChange::Unchanged);
        // A trusted signature is never replaced by none, or by one of a key that is not trusted.
        assert_eq!(registry.publish(&unsigned, &trusted).unwrap().change, PublishChange::SignatureKept);
        assert_eq!(registry.publish(&foreign, &trusted).unwrap().change, PublishChange::SignatureKept);
        assert_eq!(stored(), Trust::Signed { key_id: key.public().id() });
        // Nothing staged is left in the registry, and the package holds only its files.
        let names = |d: &Path| std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect::<Vec<_>>();
        assert_eq!(names(&tmp.path().join("registry/helpdesk")), ["1.2.0"]);
        // The lock files are no templates: the registry lists the one version.
        assert_eq!(registry.list().unwrap(), [("helpdesk".to_string(), "1.2.0".to_string())]);
    }

    /// Finding: a signature that is kept is reported as a trusted one only when it is one.
    #[test]
    fn a_kept_signature_is_reported_as_trusted_only_when_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::new(tmp.path().join("registry"));
        let (key, other) = (PrivateKey::generate(), PrivateKey::generate());
        let trusted = [key.public()];
        let unsigned = package();
        let mut foreign = package();
        foreign.signature = Some(other.sign(&foreign));
        registry.publish(&foreign, &trusted).unwrap();
        // The registry's signature is of a key that is not trusted; an unsigned copy has
        // nothing to put in its place. The copy still needs `allow_unsigned`.
        assert_eq!(registry.publish(&unsigned, &trusted).unwrap().change, PublishChange::UntrustedSignatureKept);
        assert_eq!(registry.load("helpdesk", "1.2.0").unwrap().trust(&trusted).unwrap(), Trust::Untrusted { key_id: other.public().id() });
        // A signature that does not verify is not a trusted one either.
        let dir = tmp.path().join("registry/helpdesk/1.2.0");
        let mut broken = other.sign(&unsigned);
        broken.digest = "0".repeat(64);
        std::fs::write(dir.join(SIGNATURE_FILE), signature_text(&broken).unwrap()).unwrap();
        assert!(registry.load("helpdesk", "1.2.0").unwrap().trust(&trusted).is_err());
        // It is not reported as an untrusted one, which would install on the operator's
        // word: no install accepts it. An unsigned copy takes it away.
        assert_eq!(registry.publish(&unsigned, &trusted).unwrap().change, PublishChange::InvalidSignatureRemoved);
        assert!(!dir.join(SIGNATURE_FILE).exists());
        assert_eq!(registry.load("helpdesk", "1.2.0").unwrap().trust(&trusted).unwrap(), Trust::Unsigned);
        assert_eq!(registry.publish(&unsigned, &trusted).unwrap().change, PublishChange::Unchanged);
        // A signed copy, of a key that is trusted or not, replaces a signature that does not verify.
        std::fs::write(dir.join(SIGNATURE_FILE), signature_text(&broken).unwrap()).unwrap();
        assert_eq!(registry.publish(&foreign, &trusted).unwrap().change, PublishChange::SignatureUpdated);
        assert_eq!(registry.load("helpdesk", "1.2.0").unwrap().trust(&trusted).unwrap(), Trust::Untrusted { key_id: other.public().id() });
        std::fs::write(dir.join(SIGNATURE_FILE), signature_text(&broken).unwrap()).unwrap();
        // Once a trusted key's signature is there, that is what is said.
        let mut signed = package();
        signed.signature = Some(key.sign(&signed));
        assert_eq!(registry.publish(&signed, &trusted).unwrap().change, PublishChange::SignatureUpdated);
        assert_eq!(registry.publish(&unsigned, &trusted).unwrap().change, PublishChange::SignatureKept);
    }

    /// Finding: the size limits are applied to the bytes the registry will hold. A package
    /// whose own compact `template.sig` just fits is not given a longer one that does not.
    #[test]
    fn a_signature_update_that_would_not_fit_leaves_the_registry_copy_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::new(tmp.path().join("registry"));
        let key = PrivateKey::generate();
        let trusted = [key.public()];
        // Files that leave room for a compact signature and not for the indented one.
        let probe = package();
        let sig = key.sign(&probe);
        let (compact, pretty) = (serde_json::to_string(&sig).unwrap().len(), signature_text(&sig).unwrap().len());
        assert!(compact < pretty);
        let fixed = files(&[]).values().map(Vec::len).sum::<usize>();
        // Five suites that take what is left, to the byte (the padding is a YAML comment).
        let sized = |i: usize, size: usize| {
            let suite = SUITE.replace("name: basics", &format!("name: b{i}"));
            format!("{suite}#{}\n", "x".repeat(size - suite.len() - 2))
        };
        let room = MAX_PACKAGE_BYTES - fixed - compact;
        let each = room / 5;
        let extra: Vec<(String, String)> = (0..5).map(|i| (format!("suites/b{i}.yaml"), sized(i, if i < 4 { each } else { room - 4 * each }))).collect();
        let extra: Vec<(&str, &str)> = extra.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let full = Package::from_files(files(&extra)).unwrap();
        let mut signed = full.clone();
        signed.signature = Some(key.sign(&full));
        assert_eq!(full.files.values().map(Vec::len).sum::<usize>() + compact, MAX_PACKAGE_BYTES);

        assert_eq!(registry.publish(&full, &trusted).unwrap().change, PublishChange::Added);
        let e = format!("{:#}", registry.publish(&signed, &trusted).unwrap_err());
        assert!(e.contains("over its limits") && e.contains("keeps its signature"), "{e}");
        // The registry's copy reads as before, and publishing it again still works.
        assert_eq!(registry.load("helpdesk", "1.2.0").unwrap().trust(&trusted).unwrap(), Trust::Unsigned);
        assert_eq!(registry.publish(&full, &trusted).unwrap().change, PublishChange::Unchanged);
        assert!(std::fs::read_dir(tmp.path().join("registry/helpdesk")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with('.')));
        // A signature that fits is still written.
        let small = package();
        let mut small_signed = small.clone();
        small_signed.signature = Some(key.sign(&small));
        let other = Registry::new(tmp.path().join("other"));
        other.publish(&small, &trusted).unwrap();
        assert_eq!(other.publish(&small_signed, &trusted).unwrap().change, PublishChange::SignatureUpdated);
    }

    /// Finding: publishers of one version go one after the other, from the read of the
    /// stored signature to the rename. An untrusted publisher that has decided to write
    /// (the registry's copy was unsigned when it read it) finishes before the trusted
    /// publisher reads, so the trusted signature is the one that stays.
    #[test]
    fn a_trusted_signature_is_not_overwritten_on_a_stale_read() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::new(tmp.path().join("registry"));
        let (key, other) = (PrivateKey::generate(), PrivateKey::generate());
        let trusted = [key.public()];
        let unsigned = package();
        let mut signed = package();
        signed.signature = Some(key.sign(&signed));
        let mut foreign = package();
        foreign.signature = Some(other.sign(&foreign));
        registry.publish(&unsigned, &trusted).unwrap();

        let (decided_tx, decided_rx) = std::sync::mpsc::channel::<()>();
        let changes = std::thread::scope(|scope| {
            let slow = scope.spawn(|| {
                registry.publish_with(&foreign, &trusted, || {
                    decided_tx.send(()).unwrap();
                    // Time for the trusted publisher to run to its end, if nothing held it.
                    std::thread::sleep(std::time::Duration::from_millis(400));
                })
            });
            decided_rx.recv().unwrap();
            let fast = registry.publish(&signed, &trusted);
            (slow.join().unwrap().unwrap().change, fast.unwrap().change)
        });
        assert_eq!(changes, (PublishChange::SignatureUpdated, PublishChange::SignatureUpdated));
        assert_eq!(registry.load("helpdesk", "1.2.0").unwrap().trust(&trusted).unwrap(), Trust::Signed { key_id: key.public().id() });
    }

    #[test]
    fn a_directory_round_trips_and_links_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("helpdesk");
        let key = PrivateKey::generate();
        let mut p = package();
        p.signature = Some(key.sign(&p));
        p.write_dir(&dir).unwrap();
        let read = Package::load_dir(&dir).unwrap();
        assert_eq!((read.digest(), read.trust(&[key.public()]).unwrap()), (p.digest(), Trust::Signed { key_id: key.public().id() }));

        // A file changed on disk after signing.
        std::fs::write(dir.join(POLICY_FILE), "ranking:\n  recency_weight: 0.9\n").unwrap();
        assert!(Package::load_dir(&dir).unwrap().trust(&[key.public()]).is_err());
        std::fs::write(dir.join(POLICY_FILE), p.file(POLICY_FILE).unwrap()).unwrap();

        // A stray file and a nested directory.
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        assert!(format!("{:#}", Package::load_dir(&dir).unwrap_err()).contains("not a file of a template package"));
        std::fs::remove_file(dir.join("notes.txt")).unwrap();
        std::fs::create_dir(dir.join("suites").join("deep")).unwrap();
        assert!(format!("{:#}", Package::load_dir(&dir).unwrap_err()).contains("is a directory"));
        std::fs::remove_dir(dir.join("suites").join("deep")).unwrap();

        #[cfg(unix)]
        {
            // A link to a file outside the package, under an allowed name; and a linked directory.
            let outside = tmp.path().join("outside.yaml");
            std::fs::write(&outside, SUITE.replace("basics", "outside")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("suites").join("outside.yaml")).unwrap();
            assert!(format!("{:#}", Package::load_dir(&dir).unwrap_err()).contains("symbolic link"));
            std::fs::remove_file(dir.join("suites").join("outside.yaml")).unwrap();
            std::fs::remove_dir_all(dir.join("suites")).unwrap();
            let elsewhere = tmp.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, dir.join("suites")).unwrap();
            assert!(format!("{:#}", Package::load_dir(&dir).unwrap_err()).contains("symbolic link"));
            // The package directory itself given as a link to a good package.
            let real = tmp.path().join("real");
            p.write_dir(&real).unwrap();
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(Package::load_dir(&real).is_ok());
            assert!(format!("{:#}", Package::load_dir(&link).unwrap_err()).contains("is a symbolic link"));
            // The same link named as `link/` and `link/.`, which the system would follow.
            for form in ["link/", "link/.", "link/./", "./link/"] {
                let named = tmp.path().join(form);
                assert!(std::fs::symlink_metadata(tmp.path().join("link/")).unwrap().is_dir(), "the system follows a link named with a trailing separator");
                assert!(format!("{:#}", Package::load_dir(&named).unwrap_err()).contains("is a symbolic link"), "{form}");
            }
            // And a real directory named those ways still reads.
            assert!(Package::load_dir(&tmp.path().join("real/")).is_ok() && Package::load_dir(&tmp.path().join("real/.")).is_ok());
        }
    }

    #[test]
    fn the_registry_keeps_one_digest_per_version() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::new(tmp.path().join("registry"));
        assert!(registry.list().unwrap().is_empty(), "a registry that does not exist yet is empty");
        let p = package();
        let first = registry.publish(&p, &[]).unwrap();
        let dir = first.dir.clone();
        assert!(dir.ends_with("helpdesk/1.2.0") && first.change == PublishChange::Added);
        assert_eq!(registry.publish(&p, &[]).unwrap(), Published { dir: dir.clone(), change: PublishChange::Unchanged }, "the same content again changes nothing");
        // Other content under the same version.
        let changed = Package::from_files(files(&[])).unwrap();
        assert!(format!("{:#}", registry.publish(&changed, &[]).unwrap_err()).contains("another digest"));
        assert_eq!(registry.load("helpdesk", "1.2.0").unwrap().digest(), p.digest());
        // Versions are listed lowest first, by number.
        for v in ["1.10.0", "1.9.0"] {
            registry.publish(&Package::from_files(files(&[(MANIFEST_FILE, &MANIFEST.replace("1.2.0", v))])).unwrap(), &[]).unwrap();
        }
        assert_eq!(registry.versions("helpdesk").unwrap(), ["1.2.0", "1.9.0", "1.10.0"]);
        assert_eq!(registry.list().unwrap().len(), 3);
        // Nothing staged is left, and names that would leave the registry are not looked up.
        assert!(std::fs::read_dir(dir.parent().unwrap()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with('.')));
        assert!(registry.load("../helpdesk", "1.2.0").is_err() && registry.load("helpdesk", "../1.2.0").is_err() && registry.versions("..").is_err());
        assert!(format!("{:#}", registry.load("helpdesk", "3.0.0").unwrap_err()).contains("not found"));
        // A directory that holds another package than its name says.
        std::fs::rename(tmp.path().join("registry/helpdesk/1.9.0"), tmp.path().join("registry/helpdesk/4.0.0")).unwrap();
        assert!(format!("{:#}", registry.load("helpdesk", "4.0.0").unwrap_err()).contains("named after its package"));
    }
}
