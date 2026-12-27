// SPDX-License-Identifier: Apache-2.0
//! `memhouse template …`: template packages (G24; TPL-01, TR-TPL-01, PK-06). Packing, signing,
//! verifying and publishing work on directories and need no database; install, upgrade and
//! rollback act on a tenant as the operator, who is named in every audit event.

use clap::Subcommand;
use memhouse_core::template_install::{self, InstallOptions, TemplateResult};
use memhouse_core::template_pkg::{self, Package, PrivateKey, PublishChange, Registry, Trust};
use memhouse_core::Config;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum TemplateCmd {
    /// The built-in and registry packages, and what is installed for the tenant
    List {
        /// Only the packages that can be installed; needs no database
        #[arg(long)]
        available: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print a package: `<name>[@<version>]` (built in or from the registry) or a directory (`./dir`)
    Show { package: String },
    /// Check a package directory and print its digest and files (what `sign` signs)
    Pack { dir: PathBuf },
    /// Generate a signing key: the private key is written to the file (mode 0600), only the public key is printed
    Keygen {
        /// The file for the private key; an existing file is never overwritten
        #[arg(long)]
        out: PathBuf,
    },
    /// Sign a package directory with a private key file: writes template.sig into it
    Sign {
        dir: PathBuf,
        /// The private key file `memhouse template keygen` wrote
        #[arg(long)]
        key: PathBuf,
    },
    /// Verify a package directory's signature against [templates] trusted_keys
    Verify { dir: PathBuf },
    /// Copy a verified package directory into the registry
    Publish {
        dir: PathBuf,
        /// Publish a package that is unsigned or signed by a key that is not trusted
        #[arg(long)]
        allow_unsigned: bool,
    },
    /// Install a template for the tenant: `<name>[@<version>]` or a package directory (`./dir`)
    Install {
        package: String,
        /// Install a package that is unsigned or signed by a key that is not trusted; the audit event says so
        #[arg(long)]
        allow_unsigned: bool,
        /// Install although the tenant has another template, which is superseded
        #[arg(long)]
        replace: bool,
        /// Who installs it, recorded with the install, the policy and the audit log (default: cli:$USER)
        #[arg(long)]
        by: Option<String>,
    },
    /// Move the tenant's template to a higher version (default: the highest available)
    Upgrade {
        name: String,
        #[arg(long)]
        to: Option<String>,
        /// A package directory to upgrade to, instead of the registry's
        #[arg(long)]
        from: Option<PathBuf>,
        #[arg(long)]
        allow_unsigned: bool,
        #[arg(long)]
        by: Option<String>,
    },
    /// Take back the tenant's template install: the one it replaced is active again
    Rollback {
        name: String,
        #[arg(long)]
        by: Option<String>,
    },
}

fn operator(by: Option<String>) -> String {
    by.unwrap_or_else(|| format!("cli:{}", std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "operator".into())))
}

/// A directory when the argument is written as a path (`./dir`, `packages/support`), else a
/// name with an optional version: a directory that happens to be called `support` is never
/// taken for the built-in template.
fn locate(cfg: &Config, package: &str) -> anyhow::Result<Package> {
    if package.contains(['/', '\\']) || package.starts_with('.') {
        return Package::load_dir(Path::new(package));
    }
    let (name, version) = match package.split_once('@') {
        Some((n, v)) => (n, Some(v)),
        None => (package, None),
    };
    template_install::resolve(cfg, name, version)
}

/// Whose word the package comes with, in words; an error for a signature that does not verify.
fn trust_line(cfg: &Config, p: &Package) -> anyhow::Result<(Trust, String)> {
    let trust = p.trust(&cfg.templates.keys()?)?;
    let line = match &trust {
        Trust::Builtin => "built in (trusted)".to_string(),
        Trust::Signed { key_id } => format!("signed by trusted key {key_id}"),
        Trust::Untrusted { key_id } => format!("signed by key {key_id}, which is not in [templates] trusted_keys"),
        Trust::Unsigned => "not signed".to_string(),
    };
    Ok((trust, line))
}

fn describe(cfg: &Config, p: &Package) -> anyhow::Result<()> {
    let m = &p.manifest;
    println!("{}  {}", p.id(), m.title);
    if !m.description.is_empty() {
        println!("  {}", m.description);
    }
    println!("  digest:   {}", p.digest());
    println!("  trust:    {}", trust_line(cfg, p).map(|(_, l)| l).unwrap_or_else(|e| format!("REFUSED: {e:#}")));
    if let Some(r) = &m.requires_memhouse {
        println!("  requires: MemHouse {r} or later");
    }
    println!("  subjects: {} (default {})", m.subject_hint, m.default_subject);
    println!("  redact:   {}", m.redact.join(", "));
    println!("  recency:  {}", m.recency_weight);
    if !m.tags.is_empty() {
        println!("  tags:     {}", m.tags.join(", "));
    }
    println!("  files:    {}", p.paths().join(", "));
    let suites: Vec<&str> = p.suites().iter().map(|s| s.name.as_str()).collect();
    println!("  suites:   {}", if suites.is_empty() { "none".to_string() } else { suites.join(", ") });
    match p.file(template_pkg::POLICY_FILE) {
        Some(text) => println!("\npolicy.yaml (compiled under the tenant's governance at install):\n{}", String::from_utf8_lossy(text).trim_end()),
        None => println!("  policy:   none (an install leaves the tenant's policy as it is)"),
    }
    println!("\nguidance:\n{}", p.guidance());
    Ok(())
}

/// A word as a POSIX shell reads it back unchanged: as it is when it holds only characters
/// no shell gives a meaning to, else in single quotes.
pub fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-.:/@%+=,".contains(c)) && !s.starts_with('-') {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The command that takes a result's install back, to copy and run. It names the tenant
/// and the configuration file this command ran with: without them the copy would act on
/// the default configuration's database, or on its tenant, which may be others. Every
/// value is one shell word, and is given as `--option=value`, so that one that starts
/// with `-` (a tenant `-beta`) is read as the value and not as an option; the template's
/// name comes after `--` for the same reason.
fn rollback_command(cfg_path: Option<&Path>, tenant: &str, name: &str) -> String {
    let config = cfg_path.map(|p| format!(" --config={}", shell_word(&p.to_string_lossy()))).unwrap_or_default();
    format!("memhouse{config} template --tenant={} rollback -- {}", shell_word(tenant), shell_word(name))
}

fn print_result(cfg_path: Option<&Path>, r: &TemplateResult) {
    let label = |i: &template_install::TemplateInstallInfo| format!("{}@{}", i.name, i.version);
    match (r.action.as_str(), &r.active, &r.previous) {
        ("rollback", Some(a), Some(p)) => println!("✓ rolled back {} for tenant {}: {} is active again", label(p), r.tenant, label(a)),
        ("rollback", None, Some(p)) => println!("✓ rolled back {} for tenant {}: no template is installed now", label(p), r.tenant),
        (action, Some(a), previous) => {
            let verb = if action == "upgrade" { "upgraded to" } else { "installed" };
            println!("✓ {verb} {} for tenant {} (signer {}, digest {})", label(a), r.tenant, a.signer, &a.digest[..12.min(a.digest.len())]);
            if let Some(p) = previous {
                println!("  replaced: {} (now {}); `{}` brings it back", label(p), p.status.as_str(), rollback_command(cfg_path, &r.tenant, &a.name));
            }
        }
        _ => println!("✓ {} for tenant {}", r.action, r.tenant),
    }
    let running = r.policy_version.map(|v| format!("v{v}")).unwrap_or_else(|| "the default policy".into());
    println!("  policy:   {} (running: {running})", r.policy.replace('_', " "));
    if !r.suites_registered.is_empty() {
        println!("  suites:   registered {}", r.suites_registered.join(", "));
    }
    if !r.suites_removed.is_empty() {
        println!("  suites:   removed {}", r.suites_removed.join(", "));
    }
    for k in &r.suites_kept {
        let why = match k.reason.as_str() {
            "replaced_by_operator" => "it was registered again since the template registered it, so it is the tenant's own now",
            _ => "it was registered meanwhile, outside the template",
        };
        println!("  suites:   kept {} as it is ({why})", k.name);
    }
}

/// Write the private key to a new file that only its owner can read.
fn write_key(out: &Path, key: &PrivateKey) -> anyhow::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(out).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => anyhow::anyhow!("{} already exists; a key file is never overwritten (name another file)", out.display()),
        _ => anyhow::anyhow!("creating {}: {e}", out.display()),
    })?;
    f.write_all(key.file_text().as_bytes())?;
    Ok(())
}

/// Read a private key from the file the operator named. On Unix a key file that others can
/// read is refused, as ssh refuses one.
fn read_key(file: &Path) -> anyhow::Result<PrivateKey> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file).map_err(|e| anyhow::anyhow!("reading the key file {}: {e}", file.display()))?.permissions().mode();
        anyhow::ensure!(mode & 0o077 == 0, "the key file {} can be read by others (mode {:o}); run `chmod 600 {}`", file.display(), mode & 0o777, file.display());
    }
    let text = std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("reading the key file {}: {e}", file.display()))?;
    PrivateKey::parse(&text).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))
}

pub async fn run(cfg_path: Option<&Path>, tenant: Option<String>, cmd: TemplateCmd) -> anyhow::Result<()> {
    // Generating a key needs no configuration at all.
    if let TemplateCmd::Keygen { out } = &cmd {
        let key = PrivateKey::generate();
        write_key(out, &key)?;
        println!("Private key written to {} (keep it secret; it is not stored anywhere else).", out.display());
        println!("Public key: {}", key.public());
        println!("Key id:     {}", key.public().id());
        println!("\nTrust it on a server by adding the public key to its configuration:\n\n[templates]\ntrusted_keys = [\"{}\"]", key.public());
        return Ok(());
    }
    let cfg = Config::load(cfg_path)?;
    let tenant_of = |cfg: &Config| tenant.clone().unwrap_or_else(|| cfg.memory.tenant.clone());
    match cmd {
        TemplateCmd::Keygen { .. } => {}
        TemplateCmd::Pack { dir } => {
            let p = Package::load_dir(&dir)?;
            println!("✓ {} is a template package: {}", dir.display(), p.id());
            println!("  digest: {}", p.digest());
            for path in p.paths() {
                println!("  {:>8} bytes  {path}", p.file(path).map_or(0, <[u8]>::len));
            }
            println!(
                "  signature: {}",
                if p.signature.is_some() { "template.sig present (check it with `memhouse template verify`)" } else { "none (sign it with `memhouse template sign`)" }
            );
        }
        TemplateCmd::Sign { dir, key } => {
            let p = Package::load_dir(&dir)?;
            let key = read_key(&key)?;
            let sig = key.sign(&p);
            // Refused before anything is written if the signature would not fit the package.
            template_pkg::write_signature(&dir, &p, &sig)?;
            println!("✓ signed {} with key {} (digest {})", p.id(), sig.key_id, sig.digest);
        }
        TemplateCmd::Verify { dir } => {
            let p = Package::load_dir(&dir)?;
            let (trust, line) = trust_line(&cfg, &p)?;
            println!("{}  digest {}", p.id(), p.digest());
            match trust {
                Trust::Builtin | Trust::Signed { .. } => println!("✓ {line}"),
                Trust::Untrusted { .. } | Trust::Unsigned => anyhow::bail!("{} is {line}: it installs only with --allow-unsigned", p.id()),
            }
        }
        TemplateCmd::Publish { dir, allow_unsigned } => {
            let p = Package::load_dir(&dir)?;
            let (trust, line) = trust_line(&cfg, &p)?;
            if matches!(trust, Trust::Untrusted { .. } | Trust::Unsigned) && !allow_unsigned {
                anyhow::bail!("{} is {line}: sign it with a trusted key, or pass --allow-unsigned to publish it as it is (it will still need --allow-unsigned to install)", p.id());
            }
            let registry = Registry::new(cfg.templates.registry());
            let done = registry.publish(&p, &cfg.templates.keys()?)?;
            let to = done.dir.display();
            match done.change {
                PublishChange::Added => println!("✓ published {} ({line}) to {to}", p.id()),
                PublishChange::Unchanged => println!("✓ {} is in the registry with this content and this signature ({line}): nothing changed in {to}", p.id()),
                PublishChange::SignatureUpdated => println!("✓ {} was in the registry with this content: its signature is now this package's ({line}) in {to}", p.id()),
                PublishChange::SignatureKept => {
                    println!(
                        "{} is in the registry with this content, signed by a trusted key; this package is {line}, so the registry's signature stays and nothing changed in {to}",
                        p.id()
                    )
                }
                PublishChange::InvalidSignatureRemoved => {
                    println!(
                        "✓ {} was in the registry with this content and a signature that does not verify (no install accepts such a copy, with or without --allow-unsigned): the bad template.sig is removed from {to}, and the registry's copy is {line} now. It installs with --allow-unsigned; to install it without, sign the package with a trusted key and publish it again",
                        p.id()
                    )
                }
                PublishChange::UntrustedSignatureKept => {
                    println!(
                        "{} is in the registry with this content and a signature that is not a trusted key's; this package is {line} and has none to put in its place, so nothing changed in {to} (the registry's copy still installs only with --allow-unsigned)",
                        p.id()
                    )
                }
            }
        }
        TemplateCmd::Show { package } => describe(&cfg, &locate(&cfg, &package)?)?,
        TemplateCmd::List { available: true, json } => {
            let list = template_install::available(&cfg)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                print_available(&list);
            }
        }
        TemplateCmd::List { available: false, json } => {
            let eng = crate::engine(cfg).await?;
            let tenant = tenant_of(&eng.cfg);
            let list = eng.template_list(&tenant).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(());
            }
            match &list.active {
                Some(a) => println!("tenant {tenant}: {}@{} installed by {} {} (signer {})", a.name, a.version, a.installed_by, a.installed_at.format("%Y-%m-%d %H:%M"), a.signer),
                None => println!("tenant {tenant}: no template installed (the configuration's template applies)"),
            }
            if !list.installs.is_empty() {
                println!("\ninstalls (newest first):");
            }
            for i in &list.installs {
                let policy = i.policy_version.map(|v| format!("policy v{v}")).unwrap_or_else(|| "no policy".into());
                println!(
                    "  {} {:<11} {:<28} {policy:<11} by {}",
                    i.installed_at.format("%Y-%m-%d %H:%M:%S"),
                    i.status.as_str(),
                    format!("{}@{}", i.name, i.version),
                    i.installed_by
                );
            }
            println!("\navailable:");
            print_available(&list.available);
        }
        TemplateCmd::Install { package, allow_unsigned, replace, by } => {
            let p = locate(&cfg, &package)?;
            let eng = crate::engine(cfg).await?;
            let r = eng.template_install(&tenant_of(&eng.cfg), &p, &operator(by), InstallOptions { allow_unsigned, replace }).await?;
            print_result(cfg_path, &r);
        }
        TemplateCmd::Upgrade { name, to, from, allow_unsigned, by } => {
            let p = match from {
                Some(dir) => {
                    anyhow::ensure!(to.is_none(), "give --to (a version of the registry) or --from (a package directory), not both");
                    let p = Package::load_dir(&dir)?;
                    anyhow::ensure!(p.name() == name, "{} holds package {}, not {name}", dir.display(), p.id());
                    p
                }
                None => template_install::resolve(&cfg, &name, to.as_deref())?,
            };
            let eng = crate::engine(cfg).await?;
            let r = eng.template_upgrade(&tenant_of(&eng.cfg), &p, &operator(by), InstallOptions { allow_unsigned, replace: false }).await?;
            print_result(cfg_path, &r);
        }
        TemplateCmd::Rollback { name, by } => {
            let eng = crate::engine(cfg).await?;
            let r = eng.template_rollback(&tenant_of(&eng.cfg), &name, &operator(by)).await?;
            print_result(cfg_path, &r);
        }
    }
    Ok(())
}

fn print_available(list: &[template_install::TemplateAvailable]) {
    for t in list {
        let trust = match (t.trusted, &t.problem) {
            (_, Some(p)) => format!("REFUSED: {p}"),
            (true, _) => format!("trusted ({})", t.signer),
            (false, _) => format!("needs --allow-unsigned ({})", t.signer),
        };
        println!("  {:<28} {:<9} {:<22} {trust}", format!("{}@{}", t.name, t.version), t.source, t.title);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// The words a POSIX shell makes of a command line that uses only single quotes, as
    /// `shell_word` writes them.
    fn shell_split(line: &str) -> Vec<String> {
        let (mut words, mut word, mut open, mut quoted) = (vec![], String::new(), false, false);
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' => {
                    quoted = !quoted;
                    open = true;
                }
                '\\' if !quoted => {
                    word.extend(chars.next());
                    open = true;
                }
                ' ' if !quoted => {
                    if open {
                        words.push(std::mem::take(&mut word));
                    }
                    open = false;
                }
                c => {
                    word.push(c);
                    open = true;
                }
            }
        }
        if open {
            words.push(word);
        }
        words
    }

    /// Finding: the printed command is the one this command's own parser reads back as a
    /// rollback of that template, for that tenant, on that configuration.
    #[test]
    fn the_rollback_command_reads_back_as_the_rollback_it_names() {
        let cases: &[(Option<&str>, &str, &str)] = &[
            (None, "beta", "helpdesk"),
            (Some("beta.toml"), "beta", "helpdesk"),
            (Some("/etc/mem house/it's.toml"), "org:acme/eu-1", "sales"),
            // A tenant, a file and a name that start with `-` are values, not options.
            (Some("-beta.toml"), "-beta", "helpdesk"),
            (Some("--config"), "--tenant", "--by"),
            (None, "acme corp", "sales"),
            (None, "a'b; rm -rf $HOME", "sales"),
            (None, "$(id)", "sales"),
            (None, "", "sales"),
        ];
        for (config, tenant, name) in cases {
            let line = rollback_command(config.map(Path::new), tenant, name);
            let cli = crate::Cli::try_parse_from(shell_split(&line)).unwrap_or_else(|e| panic!("{line:?} does not parse: {e}"));
            // (Without the option the parser falls back to $MEMHOUSE_CONFIG, as the command would.)
            if config.is_some() {
                assert_eq!(cli.config.as_deref(), config.map(Path::new), "{line}");
            }
            match cli.cmd {
                crate::Cmd::Template { tenant: Some(t), cmd: TemplateCmd::Rollback { name: n, by: None } } => assert_eq!((t.as_str(), n.as_str()), (*tenant, *name), "{line}"),
                _ => panic!("{line:?} is not a template rollback with a tenant"),
            }
        }
        assert_eq!(rollback_command(None, "beta", "helpdesk"), "memhouse template --tenant=beta rollback -- helpdesk");
        assert_eq!(rollback_command(Some(Path::new("beta.toml")), "-beta", "sales"), "memhouse --config=beta.toml template --tenant='-beta' rollback -- sales");
        // Anything a shell would split, expand or run is inside single quotes.
        assert_eq!(rollback_command(None, "a'b; rm -rf $HOME", "sales"), "memhouse template --tenant='a'\\''b; rm -rf $HOME' rollback -- sales");
        assert_eq!((shell_word(""), shell_word("--force")), ("''".to_string(), "'--force'".to_string()));
    }
}
