//! Optional reverse-proxy integration: generate, preview, validate, back up,
//! roll back.
//!
//! # What this is for
//!
//! The dashboard binds loopback and prints an SSH port-forward hint, which is
//! correct and is what most operators should use. Some cannot: a machine
//! reached through a bastion, a team that shares a browser session, an
//! operator who wants `https://host/darcbench/` behind the certificate their
//! web server already has. This generates the server configuration for that.
//!
//! # This is the most dangerous thing DARCBench does
//!
//! `docs/THREAT-MODEL.md` T-CONFIG is blunt: *"Corrupting a Plesk vhost or
//! restarting nginx on a live box is worse than any benchmark result is
//! worth."* Every other part of this program reads the operator's
//! configuration; this part writes to it, on a machine that is probably
//! serving customers right now.
//!
//! Five rules follow, and they are enforced here rather than documented and
//! hoped for.
//!
//! **1. Never write a byte into a path the web server reads.** DARCBench
//! writes exactly one file, whose name and directory are compile-time
//! constants, and it goes somewhere the server does *not* auto-include -
//! `/etc/nginx/darcbench-location.conf`, not `/etc/nginx/conf.d/`. The file is
//! inert. Nothing about the running server changes when it appears, when it is
//! edited, or when it is deleted.
//!
//! The single line that makes it live is an `include` the *operator* adds
//! inside the `server` block they choose, and this program neither writes that
//! line nor knows which file it went into. That is the one change to a live
//! configuration, it is one line, they make it, and they can see it.
//!
//! This was not the first design. The first version wrote into
//! `/etc/nginx/conf.d/`, which is included at nginx's `http` level - so a bare
//! `location` directive there is a syntax error, and the very first run
//! against a real nginx produced `"location" directive is not allowed here`.
//! The safety machinery did its job and removed the file, but the lesson is
//! the better rule above: a program that never stages anything live cannot
//! stage anything broken.
//!
//! **2. A file already at our path is moved aside, never overwritten.** And if
//! the backup itself exists, the whole operation is refused rather than
//! destroying somebody's only copy.
//!
//! **3. Never reload.** The reload is the moment a change becomes an outage,
//! and the operator knows whether now is a good moment to bounce their web
//! server while this program does not. [`apply`] prints the reload command; it
//! does not run it.
//!
//! **4. Validate with the server's own validator, or say plainly that it was
//! not validated.** A config DARCBench believes is fine is worth nothing;
//! `nginx -t` is the only opinion that matters. That means executing a binary
//! the operator installed, which is
//! [T-EXEC](../../../docs/THREAT-MODEL.md), so it goes through the same
//! hardened layer the runtime modules use: a compile-time path allow-list, an
//! ownership check on the binary *and every ancestor directory*, fixed
//! arguments, a cleared environment and a hard timeout.
//!
//! The snippet is checked in isolation, by wrapping it in a minimal complete
//! configuration in a temporary directory. That proves the syntax without
//! reading, and without needing, anything the operator wrote. [`verify`] runs
//! the live validator afterwards, once their `include` line is in place, which
//! is the check that covers the whole result.
//!
//! Because the file is inert, "could not be validated" is no longer a reason
//! to delete it - an unvalidated file nothing reads is harmless. That
//! simplification falls straight out of rule 1.
//!
//! **5. Refuse on panel-managed hosts.** Plesk, cPanel, DirectAdmin and their
//! kin *generate* the web server's configuration and rewrite it on their own
//! schedule. A snippet the operator includes by hand is at best ignored after
//! the next regeneration and at worst breaks it, and the failure surfaces
//! hours later as vhosts that stopped working. There is no `--force` for this.
//! Those panels have their own reverse-proxy feature, and it is the right
//! tool.
//!
//! # What the generated configuration contains, and why
//!
//! Two directives in it are not obvious and an operator writing this by hand
//! would very likely omit both:
//!
//! * `proxy_buffering off` (nginx) / `ProxyPass ... flushpackets=on` (Apache).
//!   The dashboard's live progress is a Server-Sent Events stream. A buffering
//!   proxy holds it until the buffer fills, so the run appears frozen and then
//!   jumps - which reads as the agent being broken.
//! * `X-Forwarded-Proto`. The session cookie is marked `Secure` when, and only
//!   when, the browser reached the agent over TLS, and the agent always speaks
//!   plain HTTP so it cannot tell on its own. Without this header the cookie
//!   is not `Secure` on an HTTPS site; with it wrongly set to `https` on a
//!   plain-HTTP site the browser discards the cookie and the event stream has
//!   no way to authenticate. It is emitted from `$scheme` rather than
//!   hardcoded, so it is right in both cases.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use darcbench_inventory::Inventory;
use darcbench_modules::runtime_exec;
use rustix::fs::{OFlags, RenameFlags, CWD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::{noteln, outln, Cli, Style};
use crate::config::{self, StatePath};

mod inspection;
use inspection::{Backup, Files, Snippet};

/// The receipt, under the state directory, that makes rollback possible.
const RECEIPT_FILE: &str = "proxy.json";

/// Suffix for a file we found at our own path and moved aside.
const BACKUP_SUFFIX: &str = ".darcbench-backup";

/// How long a config validator may run before it is killed.
///
/// `nginx -t` on a large configuration reads every included file and resolves
/// every `server_name`; ten seconds is generous for that and short enough that
/// a validator waiting on something that will never arrive does not hold the
/// operator's terminal.
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Which server, and where its files live
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Server {
    Nginx,
    Apache,
}

impl std::str::FromStr for Server {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "nginx" => Ok(Self::Nginx),
            "apache" | "apache2" | "httpd" => Ok(Self::Apache),
            other => Err(format!(
                "`{other}` is not a supported reverse proxy. DARCBench generates configuration \
                 for `nginx` and `apache` only - not because others are worse, but because a \
                 generator for a server nobody tested is a config file with an authoritative \
                 tone and no evidence behind it."
            )),
        }
    }
}

/// One way a distribution lays out a web server's configuration.
///
/// Every path here is a compile-time constant. Nothing an operator types
/// reaches a filesystem path in this module - the flags they do have choose a
/// port and a URL prefix, both of which land in the *contents* of a file whose
/// location was decided when this program was compiled.
struct Layout {
    server: Server,
    /// Where the snippet goes. Deliberately **not** an auto-included
    /// directory: the server's configuration root, where nothing scans.
    file: &'static str,
    /// A file that must exist for this layout to be the right one.
    marker: &'static str,
    /// The directive the operator adds inside their own server block.
    include_directive: &'static str,
    /// Where that directive belongs, in the operator's words.
    include_context: &'static str,
}

const LAYOUTS: &[Layout] = &[
    Layout {
        server: Server::Nginx,
        file: "/etc/nginx/darcbench-location.conf",
        marker: "/etc/nginx/nginx.conf",
        include_directive: "include /etc/nginx/darcbench-location.conf;",
        include_context: "inside the `server { ... }` block that already serves the hostname you \
                          want the dashboard on - usually in /etc/nginx/sites-enabled/ or \
                          /etc/nginx/conf.d/",
    },
    // Debian and Ubuntu.
    Layout {
        server: Server::Apache,
        file: "/etc/apache2/darcbench-location.conf",
        marker: "/etc/apache2/apache2.conf",
        include_directive: "Include /etc/apache2/darcbench-location.conf",
        include_context: "inside the <VirtualHost> that already serves the hostname you want the \
                          dashboard on - usually in /etc/apache2/sites-enabled/",
    },
    // RHEL, Fedora, Alma, Rocky.
    Layout {
        server: Server::Apache,
        file: "/etc/httpd/darcbench-location.conf",
        marker: "/etc/httpd/conf/httpd.conf",
        include_directive: "Include /etc/httpd/darcbench-location.conf",
        include_context: "inside the <VirtualHost> that already serves the hostname you want the \
                          dashboard on - usually in /etc/httpd/conf.d/",
    },
];

impl Layout {
    fn target(&self) -> PathBuf {
        PathBuf::from(self.file)
    }

    /// The directory the snippet's own file lives in, which must already exist.
    fn config_root(&self) -> &Path {
        Path::new(self.file)
            .parent()
            .unwrap_or_else(|| Path::new("/etc"))
    }

    fn reload_command(&self) -> &'static str {
        match self.server {
            Server::Nginx => "systemctl reload nginx   (or: nginx -s reload)",
            Server::Apache => "systemctl reload apache2   (or: apachectl graceful)",
        }
    }
}

/// Binaries allowed to validate a configuration, most specific first.
///
/// An allow-list for the same reason the runtime modules have one: this
/// program runs as root on shared hosts, and "whatever `nginx` resolves to on
/// `PATH`" is a decision made by whoever last wrote to a directory on it.
const NGINX_VALIDATORS: &[&str] = &[
    "/usr/sbin/nginx",
    "/usr/local/sbin/nginx",
    "/usr/bin/nginx",
    "/opt/nginx/sbin/nginx",
];

const APACHE_VALIDATORS: &[&str] = &[
    "/usr/sbin/apachectl",
    "/usr/sbin/apache2ctl",
    "/usr/local/sbin/apachectl",
    "/usr/sbin/httpd",
    "/usr/bin/apachectl",
];

// ---------------------------------------------------------------------------
// The receipt
// ---------------------------------------------------------------------------

/// What `apply` did, so `rollback` can undo exactly that and nothing else.
///
/// Written before the reload command is printed and removed by a successful
/// rollback. A rollback that guessed - "delete anything called darcbench.conf"
/// - would eventually delete a file somebody else put there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    server: String,
    /// The file DARCBench created.
    file: PathBuf,
    /// A file that was already at `file` and was moved aside.
    backup: Option<PathBuf>,
    port: u16,
    location: String,
    written_at: String,
    /// The renderer used by the released 0.2.0 agent predates this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup_sha256: Option<String>,
}

fn backup_path(target: &Path) -> PathBuf {
    let mut path = target.as_os_str().to_owned();
    path.push(BACKUP_SUFFIX);
    path.into()
}

impl Receipt {
    /// A receipt can identify one of our layouts but cannot choose a path.
    fn layout(&self) -> Result<&'static Layout> {
        let layout = LAYOUTS
            .iter()
            .find(|layout| {
                self.server == format!("{:?}", layout.server).to_lowercase()
                    && self.file.as_os_str() == layout.file
            })
            .context("the proxy receipt does not identify a supported configuration file")?;
        if let Some(backup) = &self.backup {
            anyhow::ensure!(
                backup.as_os_str() == backup_path(&layout.target()).as_os_str(),
                "unexpected backup path in the proxy receipt"
            );
        }
        if let Some(version) = &self.agent_version {
            anyhow::ensure!(
                !version.is_empty()
                    && version
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
                    && self.backup.is_some() == self.backup_sha256.is_some(),
                "invalid proxy receipt metadata"
            );
        } else {
            anyhow::ensure!(
                self.backup_sha256.is_none(),
                "a legacy proxy receipt cannot authenticate a backup"
            );
        }
        anyhow::ensure!(
            validate_location(&self.location)? == self.location,
            "the proxy receipt has an invalid prefix"
        );
        Ok(layout)
    }
}

fn receipt_path(state_dir: &Path) -> Result<PathBuf> {
    Ok(StatePath::join(state_dir, &[RECEIPT_FILE])
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .as_path()
        .to_path_buf())
}

// ---------------------------------------------------------------------------
// Input validation
// ---------------------------------------------------------------------------

/// Checks the URL prefix the operator asked for.
///
/// This is the one piece of caller input that reaches the generated file, and
/// the check is not cosmetic. An nginx `location` is terminated by `}`, so a
/// prefix containing one would close the block and everything after it would
/// be top-level directives of the operator's choosing - in a file this program
/// writes as root and the web server executes. The same is true of Apache and
/// `<`. So the grammar is an allow-list of characters that cannot terminate
/// anything, not a blocklist of the ones noticed so far.
pub(crate) fn validate_location(location: &str) -> Result<String> {
    anyhow::ensure!(
        location.starts_with('/'),
        "the URL prefix must start with `/`"
    );
    anyhow::ensure!(
        location.len() + usize::from(!location.ends_with('/')) <= 128,
        "the URL prefix must be at most 128 characters"
    );
    anyhow::ensure!(
        location
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte)),
        "the URL prefix may contain only letters, digits and `/ - _ . ~`. Anything else could \
         close the configuration block it is written into and turn a prefix into a directive."
    );
    anyhow::ensure!(
        !location.contains("..")
            && !location.contains("//")
            && !location.split('/').any(|part| part == "."),
        "the URL prefix must be a normalized path"
    );
    // A prefix without a trailing slash makes `/darcbenchfoo` match too, which
    // is a surprise nobody wants on a shared hostname.
    Ok(if location.ends_with('/') {
        location.to_string()
    } else {
        format!("{location}/")
    })
}

// ---------------------------------------------------------------------------
// Generation
// ---------------------------------------------------------------------------

fn generate(layout: &Layout, port: u16, location: &str) -> String {
    render(layout, port, location, Some(crate::runner::AGENT_VERSION))
}

/// Rollback compares the complete file with the exact bytes originally generated.
/// A receipt without a version belongs to 0.2.0 and used a different upstream URI.
fn render(layout: &Layout, port: u16, location: &str, version: Option<&str>) -> String {
    let legacy = version.is_none();
    let version = version.unwrap_or("0.2.0");
    let upstream = if legacy { location } else { "/" };
    let base = location.trim_end_matches('/');
    // Relative assets and API requests need a directory URL. Preserve the
    // bootstrap query on the redirect. Apache carries it through automatically.
    let redirect = if legacy || base.is_empty() {
        String::new()
    } else {
        match layout.server {
            Server::Nginx => format!(
                "location = {base} {{\n    absolute_redirect off;\n    return 308 {location}$is_args$args;\n}}\n\n"
            ),
            Server::Apache => format!(
                "RedirectMatch 308 \"^{}$\" \"{location}\"\n\n",
                base.replace('.', "[.]")
            ),
        }
    };
    match layout.server {
        Server::Nginx => {
            let prefix = if legacy {
                String::new()
            } else {
                format!("    proxy_set_header X-Forwarded-Prefix {location};\n")
            };
            format!(
                "# Generated by DARCBench {version}. Safe to delete: removing this file and\n\
             # reloading nginx returns the server to exactly its previous behaviour.\n\
             #\n\
             # Written by `darcbench proxy apply`; undo with `darcbench proxy rollback`.\n\
             #\n\
             # This file is inert on its own. It does nothing until an `include` for it\n\
             # appears inside a server block. DARCBench did not add that line and cannot\n\
             # remove it: editing your configuration is yours to do and to undo.\n\
             \n\
             {redirect}location {location} {{\n\
             \x20   proxy_pass http://127.0.0.1:{port}{upstream};\n\
             \x20   proxy_http_version 1.1;\n\
             \n\
             \x20   proxy_set_header Host              $host;\n\
             \x20   proxy_set_header X-Real-IP         $remote_addr;\n\
             \x20   proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;\n\
             \x20   # The agent always speaks plain HTTP, so it cannot tell whether the\n\
             \x20   # browser reached it over TLS - and it marks the session cookie `Secure`\n\
             \x20   # only when it did. From $scheme, so it is correct on both.\n\
             \x20   proxy_set_header X-Forwarded-Proto $scheme;\n{prefix}\
             \n\
             \x20   # The dashboard's live progress is a Server-Sent Events stream. A\n\
             \x20   # buffering proxy holds it until the buffer fills, so a running\n\
             \x20   # benchmark appears frozen and then jumps.\n\
             \x20   proxy_buffering off;\n\
             \x20   proxy_cache off;\n\
             \x20   proxy_read_timeout 3600s;\n\
             \x20   chunked_transfer_encoding off;\n\
             }}\n"
            )
        }
        Server::Apache => {
            let modules = if legacy {
                "proxy proxy_http"
            } else {
                "proxy proxy_http alias headers"
            };
            let headers = if legacy {
                "    RequestHeader set X-Forwarded-Proto \"https\" env=HTTPS\n    SetEnvIf X-Forwarded-Proto \"^$\" no_proto\n".to_string()
            } else {
                format!("    RequestHeader set X-Forwarded-Proto \"expr=%{{REQUEST_SCHEME}}\"\n    RequestHeader set X-Forwarded-Prefix \"{location}\"\n")
            };
            format!(
            "# Generated by DARCBench {version}. Safe to delete: removing this file and\n\
             # reloading Apache returns the server to exactly its previous behaviour.\n\
             #\n\
             # Written by `darcbench proxy apply`; undo with `darcbench proxy rollback`.\n\
             #\n\
             # This file is inert on its own. It does nothing until an `Include` for it\n\
             # appears inside a <VirtualHost>. DARCBench did not add that line and cannot\n\
             # remove it: editing your configuration is yours to do and to undo.\n\
             #\n\
             # Needs mod_proxy and mod_proxy_http:\n\
             #   a2enmod {modules}     (Debian/Ubuntu)\n\
             \n\
             {redirect}<Location {location}>\n\
             \x20   ProxyPass        http://127.0.0.1:{port}{upstream} flushpackets=on timeout=3600\n\
             \x20   ProxyPassReverse http://127.0.0.1:{port}{upstream}\n\
             \n\
             \x20   # See the nginx equivalent for why this header is derived rather\n\
             \x20   # than hardcoded: the agent speaks plain HTTP and marks its session\n\
             \x20   # cookie `Secure` only when the browser used TLS.\n\
             {headers}</Location>\n"
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Preconditions
// ---------------------------------------------------------------------------

/// Everything that must be true before a byte is written.
fn preflight(server: Server) -> Result<&'static Layout> {
    // Panels first. On a Plesk or cPanel box nothing below matters, because
    // the answer is no whatever the rest of the machine looks like.
    let inventory = Inventory::collect();
    if let Some(panel) = inventory.software.panels.first() {
        anyhow::bail!(
            "{} is installed on this machine ({}), and it generates the web server's \
             configuration itself. A file dropped beside that is at best ignored and at worst \
             breaks the next regeneration - hours later, as vhosts that stopped working. There \
             is no --force for this: use {}'s own reverse-proxy feature, which is the right tool \
             and knows how to survive a regeneration.",
            panel.name,
            panel.evidence,
            panel.name
        );
    }

    let layout = LAYOUTS
        .iter()
        .find(|layout| layout.server == server && Path::new(layout.marker).exists())
        .ok_or_else(|| {
            let looked_for: Vec<&str> = LAYOUTS
                .iter()
                .filter(|layout| layout.server == server)
                .map(|layout| layout.marker)
                .collect();
            anyhow::anyhow!(
                "no {server:?} installation found. Looked for {}. DARCBench will not create a \
                 configuration directory that does not exist: on a machine without that server, \
                 a file there is a file nothing reads and nobody expects.",
                looked_for.join(", ")
            )
        })?;

    anyhow::ensure!(
        layout.config_root().is_dir(),
        "{} exists but {} is not a directory.",
        layout.marker,
        layout.config_root().display()
    );
    Ok(layout)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Prints what would be written, and writes nothing.
pub(crate) fn preview(
    cli: &Cli,
    style: &Style,
    server: &str,
    port: u16,
    location: &str,
) -> Result<i32> {
    let server: Server = server.parse().map_err(|e: String| anyhow::anyhow!(e))?;
    config::validate_port(port).map_err(anyhow::Error::msg)?;
    let location = validate_location(location)?;
    let layout = preflight(server)?;
    let body = generate(layout, port, &location);

    if cli.json {
        outln!(
            "{}",
            serde_json::json!({
                "kind": "proxy-preview",
                "server": format!("{server:?}").to_lowercase(),
                "file": layout.target(),
                "include_directive": layout.include_directive,
                "reload_command": layout.reload_command(),
                "configuration": body,
            })
        );
    } else {
        outln!(
            "{}",
            style.bold(&format!("Would write {}", layout.target().display()))
        );
        outln!();
        outln!("{body}");
        outln!("{}", style.bold("Then add one line, yourself:"));
        outln!("    {}", layout.include_directive);
        outln!("  {}", style.dim(layout.include_context));
        outln!();
        outln!(
            "{}",
            style.dim("Nothing has been written. `darcbench proxy apply --confirm` writes it.")
        );
    }
    Ok(0)
}

/// Writes the file, validates the server's whole configuration, and stops.
pub(crate) fn apply(
    cli: &Cli,
    style: &Style,
    state_dir: &Path,
    server: &str,
    port: u16,
    location: &str,
    confirm: bool,
) -> Result<i32> {
    let server: Server = server.parse().map_err(|e: String| anyhow::anyhow!(e))?;
    config::validate_port(port).map_err(anyhow::Error::msg)?;
    let location = validate_location(location)?;
    let layout = preflight(server)?;

    if !confirm {
        noteln!(
            "{}",
            style.yellow(
                "This writes a file into your web server's configuration directory. Re-run with \
                 --confirm once you have read `darcbench proxy preview`."
            )
        );
        return Ok(2);
    }

    config::prepare_state_dir(state_dir)?;
    let _state_guard = lock_directory(state_dir)?;
    let _config_guard = lock_directory(layout.config_root())?;
    let receipt_file = receipt_path(state_dir)?;
    if receipt_file.try_exists()? {
        noteln!(
            "{}",
            style.red(&format!(
                "DARCBench has already written a proxy configuration; its receipt is at {}. Roll \
                 that back before writing another, so there is never more than one file this \
                 program is responsible for.",
                receipt_file.display()
            ))
        );
        return Ok(2);
    }

    let target = layout.target();
    let original = original_to_stage(&target)?;
    anyhow::ensure!(
        !original
            .as_deref()
            .is_some_and(|bytes| bytes.starts_with(b"# Generated by DARCBench ")),
        "{} is already managed by DARCBench. Roll back the original installation first.",
        target.display()
    );
    let backup = backup_path(&target);
    anyhow::ensure!(
        read_regular(&backup, MAX_CONFIG_BYTES)?.is_none(),
        "{} already exists. Preserve it before installing a new snippet.",
        backup.display()
    );
    let body = generate(layout, port, &location);
    let receipt = Receipt {
        server: format!("{server:?}").to_lowercase(),
        file: target.clone(),
        backup: original.as_ref().map(|_| backup),
        port,
        location: location.clone(),
        written_at: darcbench_protocol::Timestamp::now().to_rfc3339(),
        agent_version: Some(crate::runner::AGENT_VERSION.to_string()),
        backup_sha256: original.as_deref().map(fingerprint),
    };
    // Reserve and sync the recovery record before displacing the first byte.
    write_receipt(&receipt_file, &receipt)?;
    if let Some(backup) = &receipt.backup {
        move_aside(&target, backup)?;
    }
    if let Err(error) = write_config(&target, &body) {
        undo_files(&receipt_file, &receipt, &target, &body).with_context(|| {
            format!("installation failed ({error:#}) and rollback needs attention")
        })?;
        return Err(error);
    }

    // Checked in isolation, by wrapping the snippet in a minimal complete
    // configuration in a temporary directory. That proves the syntax without
    // reading, and without needing, anything the operator wrote.
    let checked = validate_snippet(layout, &target);
    if let Validation::Failed { validator, output } = &checked {
        // The file is inert, so leaving it would harm nothing - but a broken
        // snippet the operator is about to `include` is a trap, and removing
        // it is what keeps `apply` from ever handing them one.
        undo_files(&receipt_file, &receipt, &target, &body).with_context(|| {
            format!("{validator} rejected the snippet and rollback needs attention")
        })?;
        noteln!(
            "{}",
            style.red(&format!(
                "{validator} rejected the generated configuration, so it has been removed and \
                 anything it displaced has been put back. Nothing on this machine was ever going \
                 to read it - it is removed so you are not handed a broken snippet to \
                 include.\n\n{output}"
            ))
        );
        return Ok(2);
    }

    report_applied(cli, style, layout, &receipt, &checked);
    Ok(0)
}

/// Runs the server's own validator against the live configuration.
///
/// The check that covers the whole result, for after the operator has added
/// their `include` line. [`apply`] can only prove the snippet parses on its
/// own; this proves it parses where they put it.
pub(crate) fn verify(cli: &Cli, style: &Style, server: &str) -> Result<i32> {
    let server: Server = server.parse().map_err(|e: String| anyhow::anyhow!(e))?;
    let layout = preflight(server)?;
    let checked = validate(layout, &[], None);

    let (ok, detail) = match &checked {
        Validation::Passed { validator, output } => (true, format!("{validator}: {output}")),
        Validation::Failed { validator, output } => (false, format!("{validator}: {output}")),
        Validation::Unavailable { reason } => (false, reason.clone()),
    };

    if cli.json {
        outln!(
            "{}",
            serde_json::json!({ "kind": "proxy-verify", "valid": ok, "detail": detail })
        );
    } else if ok {
        outln!("{}", style.green("The live configuration is valid."));
        outln!("  {detail}");
        outln!();
        outln!("  Reload to make it take effect:");
        outln!("    {}", layout.reload_command());
    } else {
        noteln!("{}", style.red("The live configuration is not valid."));
        noteln!("  {detail}");
        noteln!();
        noteln!(
            "{}",
            style.dim(
                "DARCBench has not reloaded anything, so your server is still running its last \
                 good configuration. `darcbench proxy rollback --confirm` removes the snippet; \
                 the `include` line is yours to remove."
            )
        );
    }
    Ok(if ok { 0 } else { 2 })
}

/// Removes what `apply` created and restores what it displaced.
pub(crate) fn rollback(
    cli: &Cli,
    style: &Style,
    state_dir: &Path,
    confirm: bool,
    force: bool,
) -> Result<i32> {
    let receipt_file = receipt_path(state_dir)?;
    let Some(receipt) = read_receipt(&receipt_file)? else {
        noteln!(
            "{}",
            style.yellow(&format!(
                "No proxy configuration to roll back: there is no receipt at {}. DARCBench \
                 removes only files it recorded creating, because a rollback that guessed would \
                 eventually delete something somebody else put there.",
                receipt_file.display()
            ))
        );
        return Ok(2);
    };
    let layout = receipt.layout()?;

    if !confirm {
        outln!("Would remove {}", receipt.file.display());
        if let Some(backup) = &receipt.backup {
            outln!(
                "Would restore {} to {}",
                backup.display(),
                receipt.file.display()
            );
        }
        outln!();
        outln!(
            "{}",
            style.dim("Nothing has been removed. Re-run with --confirm.")
        );
        return Ok(2);
    }

    let _state_guard = lock_directory(state_dir)?;
    // The web server and its whole configuration can be uninstalled first.
    // With no original to give back, only the receipt is left to clear.
    if receipt.backup.is_none() && is_missing(layout.config_root())? {
        std::fs::remove_file(&receipt_file)
            .with_context(|| format!("could not remove {}", receipt_file.display()))?;
        if cli.json {
            outln!(
                "{}",
                serde_json::json!({ "kind": "proxy-rollback", "removed": serde_json::Value::Null })
            );
        } else {
            outln!(
                "{} no longer exists, so there was no file to remove. Cleared the receipt.",
                layout.config_root().display()
            );
        }
        return Ok(0);
    }
    let _config_guard = lock_directory(layout.config_root())?;
    let target = layout.target();
    // Removing the snippet while something still includes it guarantees an
    // outage at the next reload - and that reload may be for an unrelated
    // reason, days later, by somebody who has never heard of DARCBench. So
    // the config tree is searched for references first, and a live one stops
    // this rather than producing a warning nobody reads.
    if !force {
        let search = find_reference(&target);
        if let Reference::Unknown(place) = &search {
            noteln!(
                "{}",
                style.red(&format!(
                    "Could not check all of {} for an include of {}. The first gap was {place}. \
                     Removing a file your server still includes would stop it at the next \
                     reload.\n\n\
                     Check for yourself, then use `--force` to skip this search.",
                    layout.config_root().display(),
                    receipt.file.display()
                ))
            );
            return Ok(2);
        }
        if let Reference::Found(reference) = search {
            noteln!(
                "{}",
                style.red(&format!(
                    "{reference} still includes {}. Removing the file now would leave your \
                     server unable to start at the next reload - which might be days from now, \
                     for an unrelated reason, done by somebody who has never heard of \
                     DARCBench.\n\n\
                     Remove that line first, then run this again. `--force` skips this check if \
                     you know what you are doing.",
                    receipt.file.display()
                ))
            );
            return Ok(2);
        }
    }

    let body = render(
        layout,
        receipt.port,
        &receipt.location,
        receipt.agent_version.as_deref(),
    );
    undo_files(&receipt_file, &receipt, &target, &body)?;
    let reload = layout.reload_command();

    if cli.json {
        outln!(
            "{}",
            serde_json::json!({ "kind": "proxy-rollback", "removed": receipt.file })
        );
    } else {
        outln!("{}", style.green("Rolled back."));
        outln!("  Removed {}", receipt.file.display());
        if receipt.backup.is_some() {
            outln!("  Restored the file that was there before.");
        }
        outln!();
        outln!("  Reload when convenient:");
        outln!("    {reload}");
    }
    Ok(0)
}

/// Reports whether a DARCBench proxy configuration is installed.
pub(crate) fn status(cli: &Cli, style: &Style, state_dir: &Path) -> Result<i32> {
    let receipt_file = receipt_path(state_dir)?;
    let receipt = read_receipt(&receipt_file)?;

    match receipt {
        None => {
            if cli.json {
                outln!(
                    "{}",
                    serde_json::json!({ "kind": "proxy-status", "installed": false })
                );
            } else {
                outln!("No proxy receipt exists in this state directory.");
            }
            Ok(0)
        }
        Some(receipt) => {
            // The file is checked rather than assumed. An operator who deleted
            // it by hand should be told the receipt is stale, not told the
            // configuration is present.
            let layout = receipt.layout()?;
            let _state = lock_directory(state_dir)?;
            anyhow::ensure!(
                read_receipt(&receipt_file)?.as_ref() == Some(&receipt),
                "proxy receipt changed during the status check"
            );
            let _config = if is_missing(layout.config_root())? {
                None
            } else {
                Some(lock_directory(layout.config_root())?)
            };
            let body = render(
                layout,
                receipt.port,
                &receipt.location,
                receipt.agent_version.as_deref(),
            );
            let files = Files::read(&receipt, &layout.target(), &body)?;
            if cli.json {
                outln!(
                    "{}",
                    serde_json::json!({
                        "kind": "proxy-status",
                        "installed": true,
                        "file_present": files.snippet != Snippet::Missing,
                        "snippet_status": files.snippet,
                        "backup_status": files.backup,
                        "matches_receipt": files.matches_receipt(),
                        "receipt": receipt,
                    })
                );
            } else {
                outln!("{}", style.bold("DARCBench proxy configuration"));
                outln!("  Server    {}", receipt.server);
                outln!("  File      {}", receipt.file.display());
                outln!("  Prefix    {}", receipt.location);
                outln!("  Agent     127.0.0.1:{}", receipt.port);
                outln!("  Written   {}", receipt.written_at);
                outln!("  Snippet   {}", files.snippet_message());
                outln!("  Backup    {}", files.backup_message());
                if !files.matches_receipt() {
                    outln!(
                        "{}",
                        style.yellow("  Review the files and receipt before making changes.")
                    );
                }
                outln!(
                    "  Check the live configuration separately with `proxy verify --server {}`.",
                    receipt.server
                );
            }
            Ok(if files.matches_receipt() { 0 } else { 2 })
        }
    }
}

// ---------------------------------------------------------------------------
// Filesystem and validation helpers
// ---------------------------------------------------------------------------

/// Writes the configuration at 0644, world-readable and root-only-writable.
///
/// Readable because the web server may run as an unprivileged user and has to
/// read it; writable by nobody else for the reason every other file this
/// program creates is - a config file a local user can edit is a config file a
/// local user can turn into a proxy to anywhere.
fn write_config(target: &Path, body: &str) -> Result<()> {
    write_new(target, body.as_bytes(), 0o644)
}

fn write_new(target: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    // A restrictive umask can turn a requested 0644 snippet into 0600,
    // preventing the server account from reading it. Start private, then
    // apply the intended mode to the open file after writing the whole body.
    // Never change process-wide umask or reopen a possibly replaced path.
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)
        .with_context(|| format!("could not create {}", target.display()))?;
    if let Err(error) = file
        .write_all(bytes)
        .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(mode)))
        .and_then(|()| file.sync_all())
    {
        // Only discard our own incomplete file. A replacement belongs to the
        // operator, even if it appeared while this descriptor was open.
        let written = file.metadata()?;
        let current = target.symlink_metadata()?;
        if (written.dev(), written.ino()) == (current.dev(), current.ino()) {
            std::fs::remove_file(target)?;
        }
        return Err(error).with_context(|| format!("could not write {}", target.display()));
    }
    Ok(())
}

const MAX_CONFIG_BYTES: u64 = 4 << 20;

/// Only a path that is certainly absent. A permission error is not absence.
fn is_missing(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// Serialize apply and rollback across processes without creating lock files
/// in a web server's configuration tree.
fn lock_directory(dir: &Path) -> Result<File> {
    anyhow::ensure!(
        dir.canonicalize()? == dir,
        "unsafe proxy directory {}",
        dir.display()
    );
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(dir)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o022 == 0,
        "proxy directory {} must belong to the caller and be writable only by its owner",
        dir.display()
    );
    file.try_lock()
        .with_context(|| format!("cannot lock {}", dir.display()))?;
    Ok(file)
}

/// Absence is distinct from an unreadable, linked, special or oversized file.
fn read_regular(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    let entry = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(entry.is_file(), "{} must be a regular file", path.display());
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && (entry.dev(), entry.ino()) == (meta.dev(), meta.ino())
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o022 == 0,
        "refusing an untrusted proxy file at {}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= limit,
        "{} is too large",
        path.display()
    );
    Ok(Some(bytes))
}

fn fingerprint(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn move_aside(from: &Path, to: &Path) -> Result<()> {
    rustix::fs::renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
        .with_context(|| format!("could not move {} to {}", from.display(), to.display()))
}

/// All ownership and content checks precede deletion. A failed restore keeps
/// both the backup and the receipt, so a later retry can finish the operation.
fn undo_files(receipt_file: &Path, receipt: &Receipt, target: &Path, body: &str) -> Result<()> {
    anyhow::ensure!(
        read_receipt(receipt_file)?.as_ref() == Some(receipt),
        "proxy receipt changed before rollback"
    );
    let files = Files::read(receipt, target, body)?;
    if files.snippet != Snippet::OriginalRestored {
        let backup = backup_path(target);
        anyhow::ensure!(
            files.snippet != Snippet::Modified,
            "the snippet {} was modified. Preserve it and inspect the receipt before retrying",
            target.display()
        );
        anyhow::ensure!(
            files.backup_ok(),
            "cannot verify the original backup at {}. Review it manually. The receipt was retained",
            backup.display()
        );
        if files.snippet == Snippet::Matches {
            std::fs::remove_file(target)
                .with_context(|| format!("could not remove {}", target.display()))?;
        }
        if files.backup == Backup::Verified {
            move_aside(&backup, target)?;
        }
    }
    std::fs::remove_file(receipt_file)
        .with_context(|| format!("could not remove {}", receipt_file.display()))
}

/// What a search of the configuration tree established.
#[derive(Debug, PartialEq, Eq)]
enum Reference {
    Found(String),
    /// Everything was read and nothing names the snippet.
    Absent,
    /// Something could not be read. That is not evidence of absence.
    Unknown(String),
}

fn original_to_stage(target: &Path) -> Result<Option<Vec<u8>>> {
    let original = read_regular(target, MAX_CONFIG_BYTES)?;
    match find_reference(target) {
        Reference::Found(reference) => anyhow::bail!(
            "{reference} already names {}. Remove the include before staging a snippet",
            target.display()
        ),
        // An existing operator file could be in use. Never move it out
        // of the way on the strength of a partial search.
        Reference::Unknown(place) if original.is_some() => anyhow::bail!(
            "Cannot rule out a reference to {}. The first gap was {place}. \
             Review the configuration before replacing the existing file",
            target.display()
        ),
        Reference::Absent | Reference::Unknown(_) => Ok(original),
    }
}

/// Finds a configuration file that still names `snippet`, if one does.
///
/// Read-only, and bounded three ways: depth, file count and file size. This
/// walks a directory tree on somebody's production server, so a symlink loop
/// or a stray multi-gigabyte file in `/etc/nginx` must be a bounded
/// disappointment rather than a hang. Reaching a bound is reported, never
/// mistaken for a clean result.
///
/// Links are followed, because the server follows them and a vhost is often a
/// link to an application's own directory. Each directory is read once,
/// whatever leads to it. A file elsewhere that an include names by its path is
/// not found.
///
/// A match on the file name, not a parser. Servers resolve relative includes
/// against their own root, so the full path is often not what a vhost says. It
/// over-reports - a commented-out include counts - and that is the right
/// direction: the cost of a false positive is an operator being told to check
/// a line, and the cost of a false negative is their web server failing to
/// start.
fn find_reference(snippet: &Path) -> Reference {
    const MAX_DEPTH: usize = 16;
    const MAX_FILES: usize = 20_000;
    /// Distributions link these from the root to libraries, logs and sockets.
    const NOT_CONFIGURATION: [&str; 3] = ["modules", "logs", "run"];

    let (Some(root), Some(needle)) = (snippet.parent(), snippet.file_name()) else {
        return Reference::Unknown(snippet.display().to_string());
    };
    let needle = needle.as_encoded_bytes();
    let identity = |meta: &std::fs::Metadata| (meta.dev(), meta.ino());
    let itself = std::fs::symlink_metadata(snippet)
        .ok()
        .map(|meta| identity(&meta));
    let mut visited = std::collections::HashSet::new();
    let mut queue = vec![(root.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    let mut skipped = None;
    let mut skip = |path: &Path, why: &str| {
        skipped.get_or_insert_with(|| format!("{} ({why})", path.display()));
    };

    'tree: while let Some((dir, depth)) = queue.pop() {
        if depth > MAX_DEPTH {
            skip(&dir, "too deep");
            continue;
        }
        let entries = match std::fs::metadata(&dir).and_then(|meta| {
            let first_visit = visited.insert(identity(&meta));
            first_visit.then(|| std::fs::read_dir(&dir)).transpose()
        }) {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(error) => {
                skip(&dir, &error.to_string());
                continue;
            }
        };
        for entry in entries {
            let (path, meta) = match entry.and_then(|entry| {
                let path = entry.path();
                std::fs::symlink_metadata(&path).map(|meta| (path, meta))
            }) {
                Ok(found) => found,
                Err(error) => {
                    skip(&dir, &error.to_string());
                    continue;
                }
            };
            let link = meta.is_symlink();
            let meta = if link {
                match std::fs::metadata(&path) {
                    Ok(meta) => meta,
                    // Dangling already. Nothing the server can read there.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        skip(&path, &error.to_string());
                        continue;
                    }
                }
            } else {
                meta
            };
            if meta.is_dir() {
                let other = link
                    && dir == root
                    && NOT_CONFIGURATION.iter().any(|name| path.ends_with(name));
                if !other {
                    queue.push((path, depth + 1));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if itself == Some(identity(&meta)) {
                if link {
                    // `include sites-enabled/*` would stop at a dangling link.
                    return Reference::Found(path.display().to_string());
                }
                continue;
            }
            seen += 1;
            if seen > MAX_FILES {
                skip(root, "too many files");
                break 'tree;
            }
            if meta.len() > MAX_CONFIG_BYTES {
                skip(&path, "too large");
                continue;
            }
            // Bytes, not text. One Latin-1 comment must not hide a live include.
            // Bound the actual read too. A file may grow after metadata
            // collection. Unlike a managed file, a config can be a symlink.
            let mut body = Vec::new();
            match File::options()
                .read(true)
                .custom_flags(OFlags::NONBLOCK.bits() as i32)
                .open(&path)
                .and_then(|file| {
                    let opened = file.metadata()?;
                    if !opened.is_file() || identity(&opened) != identity(&meta) {
                        return Err(std::io::Error::other("changed during scan"));
                    }
                    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut body)
                }) {
                Ok(_) if body.len() as u64 > MAX_CONFIG_BYTES => {
                    skip(&path, "too large");
                    continue;
                }
                Ok(_) => {}
                Err(error) => {
                    skip(&path, &error.to_string());
                    continue;
                }
            }
            for (index, line) in body.split(|byte| *byte == b'\n').enumerate() {
                if line.windows(needle.len()).any(|part| part == needle) {
                    return Reference::Found(format!("{}:{}", path.display(), index + 1));
                }
            }
        }
    }
    skipped.map_or(Reference::Absent, Reference::Unknown)
}

fn write_receipt(path: &Path, receipt: &Receipt) -> Result<()> {
    write_new(path, &serde_json::to_vec_pretty(receipt)?, 0o600)?;
    File::open(path.parent().context("missing receipt directory")?)?.sync_all()?;
    Ok(())
}

fn read_receipt(path: &Path) -> Result<Option<Receipt>> {
    let state = path.parent().context("missing receipt directory")?;
    if !state.try_exists()? {
        return Ok(None);
    }
    config::validate_state_dir_location(state)?;
    read_regular(path, 16 << 10)?
        .map(|raw| {
            serde_json::from_slice(&raw)
                .with_context(|| format!("{} is unreadable", path.display()))
        })
        .transpose()
}

enum Validation {
    Passed {
        validator: String,
        output: String,
    },
    Failed {
        validator: String,
        output: String,
    },
    /// No validator this program is willing to execute.
    Unavailable {
        reason: String,
    },
}

/// Asks the server whether a configuration is valid.
///
/// Through [`runtime_exec`], which is the layer ADR-0013 built for the runtime
/// modules: a compile-time path allow-list, an ownership check on the binary
/// and every ancestor directory, fixed arguments, a cleared environment and a
/// hard timeout. The reasoning transfers exactly - this program often runs as
/// root on a shared host, and executing "whatever `nginx` resolves to" hands
/// root to whoever last wrote to a directory on `PATH`.
///
/// `extra` and `prefix` are how the isolated check points the validator at a
/// generated wrapper instead of the live configuration. They are built here,
/// never by a caller outside this module, so the argument vector stays fixed
/// in the sense T-EXEC requires: it is never assembled from anything a user
/// typed.
fn validate(layout: &Layout, extra: &[&str], _prefix: Option<&Path>) -> Validation {
    let (candidates, base): (&[&str], &[&str]) = match layout.server {
        Server::Nginx => (NGINX_VALIDATORS, &["-t"]),
        Server::Apache => (APACHE_VALIDATORS, &["-t"]),
    };

    let (found, rejections) = runtime_exec::discover(candidates);
    let Some(validator) = found else {
        let mut reason = format!(
            "No config validator was found among {}.",
            candidates.join(", ")
        );
        for rejection in &rejections {
            // A rejected binary is a much more useful thing to report than an
            // absent one: it means the operator has the server installed at a
            // path this program refuses to execute, and they can act on that.
            reason.push_str(&format!(
                "\n  {} was refused: {}",
                rejection.path.display(),
                rejection.reason
            ));
        }
        return Validation::Unavailable { reason };
    };

    let mut args: Vec<&str> = base.to_vec();
    args.extend_from_slice(extra);

    let name = validator.path.display().to_string();
    match runtime_exec::run(&validator, &args, VALIDATE_TIMEOUT) {
        Err(error) => Validation::Unavailable {
            reason: format!("{name} could not be run: {error}"),
        },
        Ok(output) => {
            // Both streams. `nginx -t` writes its verdict to stderr on success
            // as well as failure, and an operator reading a rejection wants
            // the line number it names.
            let combined = format!("{}{}", output.stdout, output.stderr)
                .trim()
                .to_string();
            if output.succeeded() {
                Validation::Passed {
                    validator: name,
                    output: combined,
                }
            } else {
                Validation::Failed {
                    validator: name,
                    output: combined,
                }
            }
        }
    }
}

/// Checks the snippet on its own, without reading the operator's config.
///
/// Wraps it in a minimal complete configuration in a fresh temporary
/// directory and validates that. What it proves is exactly what it can prove:
/// the snippet parses and its directives are legal in a server block. It does
/// not prove the result is valid where the operator puts it - that is
/// [`verify`], and it needs their `include` line to exist first.
///
/// nginx only. Apache's `-f` needs a `ServerRoot`, a module set and load paths
/// that vary per distribution, and a wrapper assembled from guesses would fail
/// for reasons that have nothing to do with the snippet - reporting a
/// perfectly good file as broken. Reported as unvalidated instead, which is
/// true and is safe because the file is inert.
fn validate_snippet(layout: &Layout, snippet: &Path) -> Validation {
    if layout.server != Server::Nginx {
        return Validation::Unavailable {
            reason: "Apache cannot be asked to check a fragment on its own without guessing at \
                     this distribution's module paths, and a wrapper built from guesses would \
                     report a good file as broken."
                .to_string(),
        };
    }

    let Ok(scratch) = scratch_dir() else {
        return Validation::Unavailable {
            reason: "could not create a temporary directory for the isolated check".to_string(),
        };
    };
    let wrapper = scratch.join("wrapper.conf");
    // `worker_connections` must exceed the number of listening sockets or
    // nginx refuses the config for a reason that has nothing to do with the
    // snippet. A port in the ephemeral range, and nothing ever listens on it:
    // `-t` parses and exits without binding.
    let body = format!(
        "events {{ worker_connections 64; }}\n         http {{\n         \x20   server {{\n         \x20       listen 127.0.0.1:59999;\n         \x20       include {};\n         \x20   }}\n         }}\n",
        snippet.display()
    );
    if std::fs::write(&wrapper, body).is_err() {
        let _ = std::fs::remove_dir_all(&scratch);
        return Validation::Unavailable {
            reason: "could not write the wrapper for the isolated check".to_string(),
        };
    }

    let wrapper_arg = wrapper.display().to_string();
    let prefix_arg = scratch.display().to_string();
    let error_log = scratch.join("error.log").display().to_string();
    let outcome = validate(
        layout,
        &["-c", &wrapper_arg, "-p", &prefix_arg, "-e", &error_log],
        Some(&scratch),
    );
    let _ = std::fs::remove_dir_all(&scratch);

    // The wrapper's own path appears in every message nginx emits about it,
    // and a temporary directory in an error an operator has to act on is
    // noise that points at a file which no longer exists.
    match outcome {
        Validation::Failed { validator, output } => Validation::Failed {
            validator,
            output: output.replace(&wrapper_arg, "<isolated check>"),
        },
        Validation::Passed { validator, output } => Validation::Passed {
            validator,
            output: output.replace(&wrapper_arg, "<isolated check>"),
        },
        other => other,
    }
}

/// A fresh directory nobody else can write to, for the isolated check.
fn scratch_dir() -> Result<PathBuf> {
    let mut raw = [0u8; 8];
    getrandom::getrandom(&mut raw).map_err(|error| anyhow::anyhow!("{error}"))?;
    let dir = std::env::temp_dir().join(format!("darcbench-proxy-check-{}", hex::encode(raw)));
    std::fs::DirBuilder::new()
        .recursive(false)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir)
}

fn report_applied(
    cli: &Cli,
    style: &Style,
    layout: &Layout,
    receipt: &Receipt,
    checked: &Validation,
) {
    let (validated, detail) = match checked {
        Validation::Passed { validator, output } => (true, format!("{validator}: {output}")),
        Validation::Failed { validator, output } => (false, format!("{validator}: {output}")),
        Validation::Unavailable { reason } => (false, reason.clone()),
    };

    if cli.json {
        outln!(
            "{}",
            serde_json::json!({
                "kind": "proxy-apply",
                "snippet_validated": validated,
                "validation_detail": detail,
                "include_directive": layout.include_directive,
                "reload_command": layout.reload_command(),
                "receipt": receipt,
            })
        );
        return;
    }
    outln!("{}", style.green("Written."));
    outln!("  File       {}", receipt.file.display());
    if let Some(backup) = &receipt.backup {
        outln!("  Displaced  {} (kept)", backup.display());
    }
    if validated {
        outln!("  Checked    {detail}");
    } else {
        // Said plainly rather than implied. The file is inert, so an
        // unvalidated one is harmless - but an operator who thinks it was
        // checked and finds out at reload time has been misled.
        outln!(
            "{}",
            style.yellow(&format!(
                "  NOT checked: {detail}\n  The file is inert, so nothing is at risk - but run \
                 `darcbench proxy verify` after you add the include line."
            ))
        );
    }
    outln!();
    outln!(
        "{}",
        style.bold("Nothing is live yet. This file is inert until you include it.")
    );
    outln!("  Add this one line, {}:", layout.include_context);
    outln!("    {}", layout.include_directive);
    outln!();
    outln!("  Then check and reload:");
    outln!("    darcbench proxy verify");
    outln!("    {}", layout.reload_command());
    outln!();
    outln!("  Undo at any time with:  darcbench proxy rollback --confirm");
    outln!();
    outln!(
        "{}",
        style.yellow(&format!(
            "The dashboard will be reachable at {} on every hostname served by that block. \
             Use HTTPS and your usual admin authentication. Keep the bootstrap fragment private \
             and exclude authorization headers, cookies and legacy token queries from logs.",
            receipt.location
        ))
    );
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_url_prefix_that_could_close_the_configuration_block_is_refused() {
        // The one piece of caller input that reaches the generated file. An
        // nginx `location` is terminated by `}`, so a prefix containing one
        // would close the block and everything after it would be top-level
        // directives - in a file this program writes as root and the web
        // server executes.
        for hostile in [
            "/a} location / { proxy_pass http://evil;",
            "/a\n}\n",
            "/a\"; }",
            "/a<Location />",
            "/a$b",
            "/a b",
            "/a\0b",
            "/a'",
            "/a\\",
        ] {
            assert!(
                validate_location(hostile).is_err(),
                "accepted {hostile:?}, which can escape the block it is written into"
            );
        }
    }

    #[test]
    fn a_prefix_that_is_not_a_prefix_is_refused() {
        assert!(validate_location("darcbench").is_err());
        assert!(validate_location("../etc").is_err());
        assert!(validate_location("/a/../../b").is_err());
        assert!(validate_location("/a/./b").is_err());
        assert!(validate_location("//host").is_err());
        assert!(validate_location("/a//b").is_err());
        assert!(validate_location(&format!("/{}", "a".repeat(200))).is_err());
    }

    #[test]
    fn a_prefix_without_a_trailing_slash_gets_one() {
        // Otherwise `/darcbench` matches `/darcbenchfoo` too, which is a
        // surprise nobody wants on a shared hostname.
        assert_eq!(validate_location("/darcbench").unwrap(), "/darcbench/");
        assert_eq!(validate_location("/darcbench/").unwrap(), "/darcbench/");
        assert_eq!(validate_location("/").unwrap(), "/");
    }

    #[test]
    fn the_generated_nginx_config_carries_the_two_directives_nobody_remembers() {
        let layout = LAYOUTS.iter().find(|l| l.server == Server::Nginx).unwrap();
        let body = generate(layout, 7842, "/darcbench/");
        // Without this the live event stream is buffered and a running
        // benchmark appears frozen.
        assert!(body.contains("proxy_buffering off"), "{body}");
        // Without this the session cookie is not `Secure` on an HTTPS site.
        assert!(
            body.contains("proxy_set_header X-Forwarded-Proto $scheme"),
            "{body}"
        );
        // From $scheme, never hardcoded: hardcoding `https` on a plain-HTTP
        // site makes the browser discard the cookie and the event stream then
        // has no way to authenticate.
        assert!(!body.contains("X-Forwarded-Proto https"), "{body}");
        assert!(body.contains("proxy_pass http://127.0.0.1:7842/;"));
        assert!(body.contains("proxy_set_header X-Forwarded-Prefix /darcbench/;"));
        assert!(body.contains("location = /darcbench {"));
        assert!(body.contains("return 308 /darcbench/$is_args$args;"));
    }

    #[test]
    fn apache_redirects_only_the_exact_mount_and_replaces_client_headers() {
        let body = generate(&LAYOUTS[1], 7842, "/tools/bench.v2/");
        assert!(body.contains("RedirectMatch 308 \"^/tools/bench[.]v2$\" \"/tools/bench.v2/\""));
        assert!(body.contains("<Location /tools/bench.v2/>"));
        assert!(body.contains("ProxyPass        http://127.0.0.1:7842/ flushpackets=on"));
        assert!(body.contains("ProxyPassReverse http://127.0.0.1:7842/\n"));
        assert!(body.contains("RequestHeader set X-Forwarded-Prefix \"/tools/bench.v2/\""));
        assert!(body.contains("RequestHeader set X-Forwarded-Proto \"expr=%{REQUEST_SCHEME}\""));
    }

    #[test]
    fn root_mount_does_not_redirect_to_itself() {
        for layout in LAYOUTS {
            let body = generate(layout, 7842, "/");
            assert!(!body.contains("308"), "{body}");
        }
    }

    #[test]
    fn unversioned_receipts_reproduce_the_released_0_2_0_snippets() {
        // SHA-256 of the original templates at tag v0.2.0 for this port and mount.
        for layout in LAYOUTS {
            let expected = match layout.server {
                Server::Nginx => "33a81bb7f0cc7a59f6844a914b0fda102e00842900548e05d36c200c324de81e",
                Server::Apache => {
                    "f639981baa2460b2a4c3d63d68e1056444780ef67a654eb435f225430e53476a"
                }
            };
            assert_eq!(
                fingerprint(render(layout, 7842, "/darcbench/", None).as_bytes()),
                expected
            );
        }
    }

    #[test]
    fn the_generated_config_points_only_at_loopback() {
        // The agent binds loopback and this file is the bridge to it. A
        // generated config that could name another host would be a
        // general-purpose proxy generator, which is not what this is.
        for layout in LAYOUTS {
            let body = generate(layout, 7842, "/darcbench/");
            assert!(body.contains("http://127.0.0.1:7842"), "{}", layout.marker);
        }
    }

    #[test]
    fn the_generated_config_says_how_to_undo_it() {
        // An operator who finds this file in six months, with no memory of
        // DARCBench, must be able to tell from the file itself that deleting
        // it is safe.
        for layout in LAYOUTS {
            let body = generate(layout, 7842, "/darcbench/");
            assert!(body.contains("Safe to delete"), "{}", layout.marker);
            assert!(body.contains("proxy rollback"), "{}", layout.marker);
            assert!(body.contains("inert"), "{}", layout.marker);
        }
    }

    #[test]
    fn every_layout_writes_a_compile_time_path_outside_any_include_directory() {
        // The rule this file rests on: DARCBench never puts a byte into a path
        // the web server reads. The first version wrote into
        // `/etc/nginx/conf.d/`, which nginx includes at the `http` level, so
        // the very first run against a real nginx produced `"location"
        // directive is not allowed here`.
        for layout in LAYOUTS {
            let target = layout.target();
            assert!(target.is_absolute(), "{target:?}");
            assert!(target.starts_with("/etc/"), "{target:?}");
            assert_eq!(target.file_name().unwrap(), "darcbench-location.conf");
            for scanned in ["conf.d", "conf-available", "conf-enabled", "sites-enabled"] {
                assert!(
                    !target.to_string_lossy().contains(scanned),
                    "{target:?} is inside {scanned}, which the server scans"
                );
            }
            // And the operator's one line must point at exactly that file.
            assert!(
                layout.include_directive.contains(layout.file),
                "{}: `{}` does not name {}",
                layout.marker,
                layout.include_directive,
                layout.file
            );
        }
    }

    #[test]
    fn an_unknown_server_is_refused_rather_than_guessed_at() {
        assert!("caddy".parse::<Server>().is_err());
        assert!("lighttpd".parse::<Server>().is_err());
        assert_eq!("NGINX".parse::<Server>().unwrap(), Server::Nginx);
        assert_eq!("httpd".parse::<Server>().unwrap(), Server::Apache);
    }

    #[test]
    fn undo_removes_what_was_made_and_restores_what_was_moved() {
        let dir = tempdir();
        let target = dir.join("darcbench-location.conf");
        let backup = backup_path(&target);
        let state = tempdir();
        let path = state.join(RECEIPT_FILE);
        let receipt = sample_receipt(true);
        write_receipt(&path, &receipt).unwrap();
        write_config(&backup, "the operator's file").unwrap();
        write_config(&target, "ours").unwrap();
        undo_files(&path, &receipt, &target, "ours").unwrap();

        assert!(!path.exists());
        assert!(!backup.exists(), "the backup was not moved back");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "the operator's file"
        );
    }

    #[test]
    fn undo_with_no_backup_leaves_nothing_behind() {
        let dir = tempdir();
        let target = dir.join("darcbench-location.conf");
        let state = tempdir();
        let path = state.join(RECEIPT_FILE);
        let receipt = sample_receipt(false);
        write_receipt(&path, &receipt).unwrap();
        write_config(&target, "ours").unwrap();
        undo_files(&path, &receipt, &target, "ours").unwrap();
        assert!(!target.exists());
        assert!(!path.exists());
    }

    #[test]
    fn status_separates_snippet_changes_from_backup_problems() {
        let original = "the operator's file";
        for (existing, snippet, backup, expected_file, expected_backup, matches) in [
            (
                false,
                Some("ours"),
                None,
                Snippet::Matches,
                Backup::NotRequired,
                true,
            ),
            (
                false,
                None,
                None,
                Snippet::Missing,
                Backup::NotRequired,
                false,
            ),
            (
                false,
                Some("ours"),
                Some("other"),
                Snippet::Matches,
                Backup::Unexpected,
                false,
            ),
            (
                true,
                Some("ours"),
                Some(original),
                Snippet::Matches,
                Backup::Verified,
                true,
            ),
            (
                true,
                Some("edited"),
                Some(original),
                Snippet::Modified,
                Backup::Verified,
                false,
            ),
            (
                true,
                None,
                Some(original),
                Snippet::Missing,
                Backup::Verified,
                false,
            ),
            (
                true,
                Some("ours"),
                None,
                Snippet::Matches,
                Backup::Missing,
                false,
            ),
            (
                true,
                Some("ours"),
                Some("edited"),
                Snippet::Matches,
                Backup::Modified,
                false,
            ),
            (
                true,
                Some(original),
                None,
                Snippet::OriginalRestored,
                Backup::Restored,
                false,
            ),
        ] {
            let dir = tempdir();
            let path = dir.join("snippet");
            let copy = backup_path(&path);
            if let Some(body) = snippet {
                write_config(&path, body).unwrap();
            }
            if let Some(body) = backup {
                write_config(&copy, body).unwrap();
            }
            let receipt = sample_receipt(existing);
            let files = Files::read(&receipt, &path, "ours").unwrap();
            assert_eq!(files.snippet, expected_file);
            assert_eq!(files.backup, expected_backup);
            assert_eq!(files.matches_receipt(), matches);
            assert!(!files.snippet_message().is_empty());
            assert!(!files.backup_message().is_empty());
            assert_eq!(std::fs::read_to_string(path).ok().as_deref(), snippet);
            assert_eq!(std::fs::read_to_string(copy).ok().as_deref(), backup);
        }
    }

    #[test]
    fn status_never_calls_a_legacy_backup_verified() {
        let dir = tempdir();
        let path = dir.join("snippet");
        write_config(&path, "ours").unwrap();
        write_config(&backup_path(&path), "the operator's file").unwrap();
        let mut receipt = sample_receipt(true);
        receipt.agent_version = None;
        receipt.backup_sha256 = None;
        let files = Files::read(&receipt, &path, "ours").unwrap();
        assert_eq!(files.backup, Backup::Unverified);
        assert!(!files.matches_receipt());
    }

    #[test]
    fn do_not_displace_an_existing_file_after_a_partial_reference_search() {
        let dir = tempdir();
        let target = dir.join("snippet");
        let other = dir.join("large.conf");
        File::create(&other)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        assert!(matches!(find_reference(&target), Reference::Unknown(_)));
        assert_eq!(original_to_stage(&target).unwrap(), None);
        write_config(&target, "original").unwrap();
        assert!(original_to_stage(&target).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        assert!(!backup_path(&target).exists());
        std::fs::write(&other, "include snippet;").unwrap();
        assert!(original_to_stage(&target).is_err());
        std::fs::remove_file(other).unwrap();
        assert_eq!(original_to_stage(&target).unwrap().unwrap(), b"original");
    }

    #[test]
    fn rollback_rejects_modified_snippets_and_missing_or_changed_backups_before_any_deletion() {
        for (snippet, original) in [
            ("edited", Some("the operator's file")),
            ("ours", Some("changed")),
            ("ours", None),
        ] {
            let dir = tempdir();
            let target = dir.join("snippet");
            let state = tempdir();
            let path = state.join(RECEIPT_FILE);
            let receipt = sample_receipt(true);
            write_receipt(&path, &receipt).unwrap();
            write_config(&target, snippet).unwrap();
            if let Some(original) = original {
                write_config(&backup_path(&target), original).unwrap();
            }
            assert!(undo_files(&path, &receipt, &target, "ours").is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), snippet);
            assert_eq!(
                std::fs::read_to_string(backup_path(&target))
                    .ok()
                    .as_deref(),
                original
            );
            assert_eq!(read_receipt(&path).unwrap(), Some(receipt));
        }
    }

    #[test]
    fn recovery_after_an_interrupted_restore_never_deletes_the_original() {
        let dir = tempdir();
        let target = dir.join("snippet");
        let state = tempdir();
        let path = state.join(RECEIPT_FILE);
        let receipt = sample_receipt(true);
        write_config(&target, "the operator's file").unwrap();
        write_receipt(&path, &receipt).unwrap();
        undo_files(&path, &receipt, &target, "ours").unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "the operator's file"
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_legacy_backup_requires_manual_review_and_stays_in_place() {
        let dir = tempdir();
        let state = tempdir();
        let target = dir.join("snippet");
        let path = state.join(RECEIPT_FILE);
        let mut receipt = sample_receipt(true);
        receipt.agent_version = None;
        assert!(receipt.layout().is_err());
        receipt.backup_sha256 = None;
        let layout = receipt.layout().unwrap();
        let body = render(layout, receipt.port, &receipt.location, None);
        write_config(&target, &body).unwrap();
        write_config(&backup_path(&target), "operator file").unwrap();
        write_receipt(&path, &receipt).unwrap();
        assert!(undo_files(&path, &receipt, &target, &body).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), body);
        assert_eq!(
            std::fs::read_to_string(backup_path(&target)).unwrap(),
            "operator file"
        );
        assert_eq!(read_receipt(&path).unwrap(), Some(receipt));
    }

    #[test]
    fn receipt_paths_and_server_must_match_a_single_compiled_layout() {
        let mut receipt = sample_receipt(true);
        assert!(receipt.layout().is_ok());
        receipt.server = "apache".into();
        assert!(receipt.layout().is_err());
        receipt.server = "nginx".into();
        receipt.backup = Some(PathBuf::from("/unexpected"));
        assert!(receipt.layout().is_err());
        receipt.file = PathBuf::from("/unexpected");
        receipt.backup = Some(backup_path(&receipt.file));
        assert!(receipt.layout().is_err());
    }

    #[test]
    fn proxy_files_reject_links_and_never_replace_a_racing_destination() {
        let dir = tempdir();
        let file = dir.join("file");
        let state = tempdir();
        let link = state.join(RECEIPT_FILE);
        write_config(&file, "untouched").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_receipt(&link).is_err());
        assert!(write_receipt(&link, &sample_receipt(false)).is_err());
        assert!(move_aside(&file, &link).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "untouched");
        std::fs::remove_file(&link).unwrap();
        std::fs::hard_link(&file, &link).unwrap();
        assert!(read_regular(&file, MAX_CONFIG_BYTES).is_err());
    }

    #[test]
    fn mutation_locks_are_exclusive_and_released_on_error_paths() {
        let dir = tempdir();
        let guard = lock_directory(&dir).unwrap();
        assert!(lock_directory(&dir).is_err());
        drop(guard);
        assert!(lock_directory(&dir).is_ok());
    }

    #[test]
    fn a_config_is_never_written_over_an_existing_file() {
        // `create_new`, so a file that appeared between the rename and the
        // write is not silently replaced.
        let dir = tempdir();
        let target = dir.join("darcbench.conf");
        std::fs::write(&target, "someone else's").unwrap();
        assert!(write_config(&target, "ours").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "someone else's");
    }

    #[test]
    fn only_the_completed_proxy_snippet_is_readable_by_the_server_account() {
        let dir = tempdir();
        let target = dir.join("darcbench.conf");
        write_config(&target, "body").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o644);
        let receipt = dir.join("receipt");
        write_new(&receipt, b"private", 0o600).unwrap();
        assert_eq!(std::fs::metadata(receipt).unwrap().mode() & 0o7777, 0o600);
    }

    #[test]
    fn a_rollback_that_would_break_the_server_finds_the_line_that_would_break_it() {
        // Removing the snippet while something still includes it guarantees an
        // outage at the next reload - which may be days later, for an
        // unrelated reason, done by somebody who has never heard of DARCBench.
        let dir = tempdir();
        let snippet = dir.join("darcbench-location.conf");
        std::fs::write(&snippet, "location / {}").unwrap();
        assert_eq!(find_reference(&snippet), Reference::Absent);

        let sites = dir.join("sites-enabled");
        std::fs::create_dir_all(&sites).unwrap();
        let vhost = sites.join("default");
        std::fs::write(
            &vhost,
            format!(
                "server {{\n  server_name _;\n  include {};\n}}\n",
                snippet.display()
            ),
        )
        .unwrap();

        let Reference::Found(found) = find_reference(&snippet) else {
            panic!("the include was not found");
        };
        assert!(found.starts_with(&vhost.display().to_string()), "{found}");
        assert!(found.ends_with(":3"), "{found}");
    }

    #[test]
    fn the_reference_scan_does_not_count_the_snippet_itself() {
        // The file names its own path in its header comment. Matching that
        // would make every rollback refuse itself.
        let dir = tempdir();
        let snippet = dir.join("darcbench-location.conf");
        std::fs::write(&snippet, format!("# {}\n", snippet.display())).unwrap();
        assert_eq!(find_reference(&snippet), Reference::Absent);
    }

    #[test]
    fn a_search_that_could_not_read_everything_never_claims_absence() {
        let found = |dir: &Path| find_reference(&dir.join("darcbench-location.conf"));

        // One byte outside UTF-8 anywhere in the vhost, and a relative include.
        let dir = tempdir();
        std::fs::write(
            dir.join("vhost"),
            b"# caf\xe9\ninclude darcbench-location.conf;\n",
        )
        .unwrap();
        assert_eq!(
            found(&dir),
            Reference::Found(format!("{}:2", dir.join("vhost").display()))
        );

        // A deep sibling must not end the search before the vhost is read.
        let dir = tempdir();
        let deep = (0..20).fold(dir.join("rules"), |path, n| path.join(n.to_string()));
        std::fs::create_dir_all(&deep).unwrap();
        assert!(matches!(found(&dir), Reference::Unknown(_)));
        std::fs::create_dir(dir.join("sites")).unwrap();
        std::fs::write(
            dir.join("sites/default"),
            "include snippets/darcbench-location.conf;",
        )
        .unwrap();
        assert!(matches!(found(&dir), Reference::Found(_)));

        let dir = tempdir();
        let large = std::fs::File::create(dir.join("blocklist")).unwrap();
        large.set_len(MAX_CONFIG_BYTES + 1).unwrap();
        let Reference::Unknown(place) = found(&dir) else {
            panic!("an unread file counted as checked");
        };
        assert!(place.contains("blocklist"), "{place}");
    }

    #[test]
    fn the_reference_scan_follows_the_links_a_server_would_follow() {
        use std::os::unix::fs::symlink;
        let found = |dir: &Path| find_reference(&dir.join("darcbench-location.conf"));
        let include = "include darcbench-location.conf;\n";

        // A vhost, and a directory of them, kept with the application.
        for directory in [false, true] {
            let (dir, application) = (tempdir(), tempdir());
            std::fs::create_dir(dir.join("sites-enabled")).unwrap();
            let link = dir.join("sites-enabled/app");
            let vhost = application.join("nginx.conf");
            std::fs::write(&vhost, include).unwrap();
            let target: &Path = if directory { &application } else { &vhost };
            symlink(target, &link).unwrap();
            let Reference::Found(place) = found(&dir) else {
                panic!("the linked include was not found");
            };
            assert!(place.starts_with(&link.display().to_string()), "{place}");
        }

        // The snippet itself, linked where the server includes everything.
        let dir = tempdir();
        let snippet = dir.join("darcbench-location.conf");
        std::fs::write(&snippet, "location / {}").unwrap();
        assert_eq!(found(&dir), Reference::Absent);
        std::fs::create_dir(dir.join("conf.d")).unwrap();
        symlink(&snippet, dir.join("conf.d/darcbench.conf")).unwrap();
        assert!(matches!(found(&dir), Reference::Found(_)));

        // What a distribution links, a cycle and a dangling link are not gaps.
        let (dir, libraries) = (tempdir(), tempdir());
        let library = std::fs::File::create(libraries.join("ngx_module.so")).unwrap();
        library.set_len(MAX_CONFIG_BYTES + 1).unwrap();
        symlink(&*libraries, dir.join("modules")).unwrap();
        symlink(&*dir, dir.join("again")).unwrap();
        symlink(dir.join("removed"), dir.join("old-site")).unwrap();
        assert_eq!(found(&dir), Reference::Absent);
    }

    #[test]
    fn a_receipt_round_trips() {
        // Rollback removes only what the receipt records, so the receipt has
        // to survive being written and read back exactly.
        let dir = tempdir();
        let path = dir.join("proxy.json");
        let receipt = sample_receipt(true);
        write_receipt(&path, &receipt).unwrap();
        assert!(write_receipt(&path, &sample_receipt(false)).is_err());
        assert_eq!(read_receipt(&path).unwrap(), Some(receipt));
    }

    fn sample_receipt(with_backup: bool) -> Receipt {
        Receipt {
            server: "nginx".to_string(),
            file: LAYOUTS[0].target(),
            backup: with_backup.then(|| backup_path(&LAYOUTS[0].target())),
            port: 7842,
            location: "/darcbench/".to_string(),
            written_at: "2026-01-01T00:00:00Z".to_string(),
            agent_version: Some(crate::runner::AGENT_VERSION.into()),
            backup_sha256: with_backup.then(|| fingerprint(b"the operator's file")),
        }
    }

    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tempdir() -> TempDir {
        TempDir(scratch_dir().unwrap())
    }
}
