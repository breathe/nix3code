//! What an authorization domain gives an agent to run with (`docs/decisions.md`,
//! "Authorization domains").
//!
//! A domain names the credentials its agents are given, each an **authority** the machine
//! has under that name (provable's trust model: a machine's routes file says how each is
//! had, and nothing is found by itself). An agent of a domain starts with nothing of the
//! login shell's for any family of tools provable knows, and then with the domain's
//! authorities, each in the form its tools read. This is a guard against accidents, not a
//! wall: every agent runs as the same user and can read that user's files.

use std::path::{Path, PathBuf};

use nc_protocol::wire::ops;
use nc_protocol::{Domain, DomainAuthority};
use provable_trust::{Acquired, Delivery, Form, Given, Routes};
use serde::Deserialize;

/// The variable an agent can read to know its domain.
pub const NAME: &str = "NIX3CODE_DOMAIN";

/// The variable, in the login shell's environment, that names the machine's routes file:
/// the one provable reads too.
pub const ROUTES: &str = "PROVABLE_AUTHORITIES";

/// The families a domain's authority can be for, and how each reaches its tools.
pub const FAMILIES: &[(&str, Delivery)] = &[
    ("ssh", Delivery::SshKey),
    ("git", Delivery::GIT_CONFIG),
    ("aws", Delivery::AWS_CREDENTIALS),
    ("kubernetes", Delivery::KUBECONFIG),
    ("github", Delivery::GITHUB_CONFIG),
    ("gcloud", Delivery::GCLOUD_CONFIG),
    ("docker", Delivery::DOCKER_CONFIG),
];

pub fn delivery(family: &str) -> Option<Delivery> {
    FAMILIES
        .iter()
        .find(|(name, _)| *name == family)
        .map(|(_, d)| *d)
}

/// Subset of `provable/machine.json` (`provable.machine.v1`) needed to find the machine's
/// routes file when `PROVABLE_AUTHORITIES` is not set in the environment.
#[derive(Deserialize)]
struct MachineConfig {
    schema: String,
    #[serde(default)]
    authorities: Option<String>,
}

fn env_nonempty<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

fn machine_file(env: &[(String, String)]) -> Option<PathBuf> {
    let dir = env_nonempty(env, "XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env_nonempty(env, "HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(dir.join("provable/machine.json"))
}

fn read_machine_authorities(file: &Path) -> Result<Option<String>, String> {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let parsed: MachineConfig =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", file.display()))?;
    if parsed.schema != "provable.machine.v1" {
        return Err(format!(
            "{}: is {:?}, not provable.machine.v1",
            file.display(),
            parsed.schema
        ));
    }
    Ok(parsed.authorities.filter(|s| !s.is_empty()))
}

/// The machine's routes, from `PROVABLE_AUTHORITIES` when set and non-empty, else from
/// `authorities` in `$XDG_CONFIG_HOME/provable/machine.json` (or `~/.config/provable/machine.json`).
/// None named: no routes, so no authority is had. A named file that cannot be read is an error,
/// never silently treated as empty routes.
pub fn routes(env: &[(String, String)]) -> Result<Routes, String> {
    let named = if let Some(file) = env_nonempty(env, ROUTES) {
        Some((ROUTES, file.to_owned()))
    } else if let Some(mfile) = machine_file(env) {
        read_machine_authorities(&mfile)?.map(|file| ("machine.json authorities", file))
    } else {
        None
    };

    match named {
        Some((source, file)) => {
            if file.contains('=') {
                return Err(format!(
                    "{source} must name the machine's routes file, not routes themselves"
                ));
            }
            Routes::read(&PathBuf::from(file))
        }
        None => Ok(Routes::default()),
    }
}

/// Consult only catalogue metadata here. Even checking a route can inspect its
/// source, and acquiring a sealed or vault route can invoke a hardware helper.
/// Both operations must use the same immutable routes we authorized.
fn authorize_delivery(
    routes: &Routes,
    domain: &Domain,
    authority: &DomainAuthority,
) -> Result<Delivery, String> {
    let family = delivery(&authority.family)
        .ok_or_else(|| format!("{} is not a family of tools", authority.family))?;
    let route = routes
        .route(&authority.name)
        .ok_or_else(|| format!("no route for {}", authority.name))?;
    match route.domain.as_deref() {
        Some(d) if d == domain.name => {}
        Some(other) => {
            return Err(format!(
                "the authority {} belongs to the domain {other}",
                authority.name
            ));
        }
        None => {
            return Err(format!(
                "the authority {} belongs to no domain on this machine",
                authority.name
            ));
        }
    }
    // Sealed and vault routes always open to a single file. Do not ask a
    // helper to materialize one for a tool which needs a directory.
    let directory = matches!(
        family,
        Delivery::GITHUB_CONFIG | Delivery::GCLOUD_CONFIG | Delivery::DOCKER_CONFIG
    );
    let compatible = match route.form {
        Form::File if directory => route.source.is_dir(),
        Form::File => route.source.is_file(),
        Form::Sealed | Form::Vault => !directory,
        Form::Hardware => {
            return Err(format!(
                "{} is a hardware signer and cannot be delivered to an agent",
                authority.name
            ));
        }
    };
    if !compatible {
        let kind = if directory { "directory" } else { "file" };
        return Err(format!(
            "{} needs an accessible {kind} for {}",
            authority.name, authority.family
        ));
    }
    Ok(family)
}

/// Provable validates the entire parent chain before opening the source.
fn acquire(
    routes: &Routes,
    domain: &Domain,
    authority: &DomainAuthority,
) -> Result<(Acquired, Delivery), String> {
    let delivery = authorize_delivery(routes, domain, authority)?;
    let acquired = routes
        .acquire(&authority.name)
        .map_err(|refusal| refusal.to_string())?;
    Ok((acquired, delivery))
}

/// Whether the machine has each of a domain's authorities, and which it has for the domain.
pub fn check(domain: &Domain, env: &[(String, String)]) -> ops::DomainChecked {
    let routes = routes(env);
    if let Err(why) = &routes {
        tracing::warn!(domain = %domain.name, error = %why, "cannot read provable routes");
    }
    let authorities = domain
        .authorities
        .iter()
        .map(|a| {
            // Asked without using it: nothing is unsealed and no hardware is asked.
            let had = routes.as_ref().map_err(Clone::clone).and_then(|r| {
                authorize_delivery(r, domain, a)?;
                r.check(&a.name).map_err(|refusal| refusal.to_string())
            });
            ops::AuthorityState {
                name: a.name.clone(),
                family: a.family.clone(),
                had: had.is_ok(),
                detail: match had {
                    Ok(had) => had.chain.join(" > "),
                    Err(why) => why,
                },
            }
        })
        .collect();
    let available = routes
        .map(|r| {
            r.named()
                .filter(|(_, route)| {
                    route.domain.as_deref() == Some(domain.name.as_str())
                        && route.form != Form::Hardware
                })
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default();
    ops::DomainChecked {
        authorities,
        available,
    }
}

/// The environment a thread's agent runs with, and what it was given (one line for each
/// authority, by name and chain, never its content). Without a domain, give
/// no credentials. Unavailable authorities are omitted and reported in `missing`.
pub struct Environment {
    pub env: Vec<(String, String)>,
    pub given: Vec<String>,
    pub missing: Vec<String>,
    /// The authorities as had. A sealed one is a private file that exists only while this
    /// is kept, so whoever starts the agent keeps it until the agent has ended.
    pub held: Vec<Acquired>,
}

pub fn environment(domain: Option<&Domain>, shell: &[(String, String)]) -> Environment {
    let base = shell
        .iter()
        .filter(|(k, _)| k != NAME && k != ROUTES)
        .cloned();
    let Some(domain) = domain else {
        return Environment {
            env: provable_trust::environment(base, &provable_trust::FAMILIES, &[]),
            given: vec![],
            missing: vec![],
            held: vec![],
        };
    };
    let routes = routes(shell);
    if let Err(why) = &routes {
        tracing::warn!(domain = %domain.name, error = %why, "cannot read provable routes");
    }
    let mut acquired = Vec::new();
    let mut missing = Vec::new();
    if let Err(why) = &routes
        && domain.authorities.is_empty()
    {
        missing.push(why.clone());
    }
    for authority in &domain.authorities {
        let had = routes
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|r| acquire(r, domain, authority));
        match had {
            Ok(pair) => acquired.push(pair),
            Err(why) => missing.push(format!("{}: {why}", authority.name)),
        }
    }
    let given: Vec<Given> = acquired
        .iter()
        .map(|(acquired, delivery)| Given {
            acquired,
            delivery: *delivery,
        })
        .collect();
    let mut env = provable_trust::environment(base, &provable_trust::FAMILIES, &given);
    env.push((NAME.into(), domain.name.clone()));
    Environment {
        env,
        given: acquired.iter().map(|(a, _)| a.used()).collect(),
        missing,
        held: acquired.into_iter().map(|(a, _)| a).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn get<'a>(env: &'a [(String, String)], k: &str) -> Option<&'a str> {
        env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    fn domain(name: &str, authorities: &[(&str, &str)]) -> Domain {
        Domain {
            id: "d1".into(),
            name: name.into(),
            roots: vec![],
            authorities: authorities
                .iter()
                .map(|(name, family)| DomainAuthority {
                    name: (*name).into(),
                    family: (*family).into(),
                })
                .collect(),
        }
    }

    /// A machine with a key for `job` and one for `oss`, and a login shell full of the
    /// user's own credentials.
    fn machine(name: &str) -> (PathBuf, Vec<(String, String)>) {
        let dir = std::env::temp_dir().join(format!("nc-domain-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for key in ["job-key", "oss-key", "loose-key"] {
            std::fs::write(dir.join(key), "secret").unwrap();
            std::fs::set_permissions(dir.join(key), std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        let routes = serde_json::json!({
            "schema": "provable.routes.v1",
            "authorities": {
                "job-git-ssh": {"domain": "job", "parent": null, "form": "file", "source": dir.join("job-key")},
                "oss-git-ssh": {"domain": "oss", "parent": null, "form": "file", "source": dir.join("oss-key")},
                "loose": {"parent": null, "form": "file", "source": dir.join("loose-key")},
            }
        });
        let file = dir.join("routes.json");
        std::fs::write(&file, routes.to_string()).unwrap();
        let shell = [
            ("PATH", "/bin"),
            ("EDITOR", "vi"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("AWS_PROFILE", "mine"),
            ("GH_TOKEN", "t"),
            ("ANTHROPIC_API_KEY", "k"),
            (ROUTES, file.to_str().unwrap()),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        (dir, shell)
    }

    #[test]
    fn no_domain_keeps_tools_but_inherits_no_authorities() {
        let (dir, mut shell) = machine("none");
        shell.push((NAME.into(), "spoofed".into()));
        shell.push(("CARGO_REGISTRY_TOKEN".into(), "fixture".into()));
        let e = environment(None, &shell);
        assert_eq!(get(&e.env, "PATH"), Some("/bin"));
        assert_eq!(get(&e.env, "EDITOR"), Some("vi"));
        for key in [
            ROUTES,
            NAME,
            "SSH_AUTH_SOCK",
            "GH_TOKEN",
            "AWS_PROFILE",
            "ANTHROPIC_API_KEY",
            "CARGO_REGISTRY_TOKEN",
        ] {
            assert_eq!(get(&e.env, key), None, "{key}");
        }
        assert!(
            get(&e.env, "GIT_SSH_COMMAND")
                .unwrap()
                .contains("IdentityFile=none")
        );
        assert!(e.given.is_empty() && e.missing.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_domains_agent_gets_its_authorities_and_none_of_the_shells_credentials() {
        let (dir, shell) = machine("given");
        let job = domain("job", &[("job-git-ssh", "ssh")]);
        let e = environment(Some(&job), &shell);
        for gone in [
            "SSH_AUTH_SOCK",
            "AWS_PROFILE",
            "GH_TOKEN",
            "ANTHROPIC_API_KEY",
            ROUTES,
        ] {
            assert_eq!(get(&e.env, gone), None, "{gone}");
        }
        assert_eq!(get(&e.env, "PATH"), Some("/bin"));
        assert_eq!(get(&e.env, "EDITOR"), Some("vi"));
        assert_eq!(get(&e.env, NAME), Some("job"));
        let ssh = get(&e.env, "GIT_SSH_COMMAND").unwrap();
        assert!(ssh.contains(dir.join("job-key").to_str().unwrap()), "{ssh}");
        // Tools that would look in the home folder are pointed away from it.
        assert!(get(&e.env, "GH_CONFIG_DIR").is_some());
        assert!(get(&e.env, "AWS_SHARED_CREDENTIALS_FILE").is_some());
        assert_eq!(e.given.len(), 1);
        assert!(e.given[0].starts_with("job: job-git-ssh"), "{:?}", e.given);
        assert!(!e.given[0].contains("secret"));
        assert!(e.missing.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delivery_shape_matches_the_tool_before_materialization() {
        let (dir, shell) = machine("shape");
        let folder = dir.join("profile");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        let catalogue = serde_json::json!({
            "schema": "provable.routes.v1",
            "authorities": {
                "folder": {"domain":"job","form":"file","source":folder},
                "file": {"domain":"job","form":"file","source":dir.join("job-key")},
                "sealed": {"domain":"job","form":"sealed","source":dir.join("job-key")},
                "vault": {"domain":"job","form":"vault","source":dir.join("job-key")},
            }
        });
        std::fs::write(dir.join("routes.json"), catalogue.to_string()).unwrap();
        for (name, family) in [
            ("folder", "ssh"),
            ("file", "github"),
            ("sealed", "gcloud"),
            ("vault", "docker"),
        ] {
            let job = domain("job", &[(name, family)]);
            let state = check(&job, &shell).authorities.remove(0);
            assert!(!state.had);
            let e = environment(Some(&job), &shell);
            assert!(e.held.is_empty());
            assert!(e.missing[0].contains(&state.detail));
        }
        let job = domain("job", &[("folder", "github")]);
        assert!(check(&job, &shell).authorities[0].had);
        assert_eq!(
            get(&environment(Some(&job), &shell).env, "GH_CONFIG_DIR"),
            folder.to_str()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn denied_routes_never_open_a_source_or_invoke_the_helper() {
        let (dir, shell) = machine("preflight");
        let marker = dir.join("helper-ran");
        let helper = dir.join("helper");
        std::fs::write(&helper, "#!/bin/sh\n: > \"${0%/*}/helper-ran\"\nexit 1\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let source = dir.join("job-key");
        let catalogue = serde_json::json!({
            "schema": "provable.routes.v1",
            "helper": helper,
            "authorities": {
                "foreign": {"domain": "oss", "form": "sealed", "source": source},
                "local": {"domain": "job", "form": "sealed", "source": source},
                "signer": {"domain": "job", "form": "hardware", "source": source},
                "absent": {"domain": "oss", "form": "file", "source": dir.join("private-path")},
            }
        });
        std::fs::write(dir.join("routes.json"), catalogue.to_string()).unwrap();
        let job = domain(
            "job",
            &[
                ("foreign", "ssh"),
                ("local", "unknown"),
                ("signer", "git"),
                ("absent", "aws"),
                ("missing", "github"),
            ],
        );
        let status = check(&job, &shell);
        assert_eq!(status.available, ["local"]);
        assert!(status.authorities.iter().all(|a| !a.had));
        assert!(!status.authorities[3].detail.contains("private-path"));
        assert!(!status.authorities[4].detail.contains("foreign"));
        let e = environment(Some(&job), &shell);
        assert!(e.given.is_empty() && e.held.is_empty());
        assert_eq!(e.missing.len(), 5);
        assert!(e.missing[0].contains("belongs to the domain oss"));
        assert!(e.missing[1].contains("not a family"));
        assert!(e.missing[2].contains("hardware signer"));
        assert!(!marker.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn another_partys_authority_is_never_given_whatever_the_domain_names() {
        let (dir, shell) = machine("other");
        let job = domain(
            "job",
            &[
                ("oss-git-ssh", "ssh"),
                ("loose", "aws"),
                ("absent", "git"),
                ("job-git-ssh", "carrier-pigeon"),
            ],
        );
        let e = environment(Some(&job), &shell);
        assert!(e.given.is_empty(), "{:?}", e.given);
        assert_eq!(e.missing.len(), 4, "{:?}", e.missing);
        assert!(e.missing[0].contains("belongs to the domain oss"));
        assert!(e.missing[1].contains("belongs to no domain"));
        assert!(!get(&e.env, "GIT_SSH_COMMAND").unwrap().contains("oss-key"));

        let checked = check(&job, &shell);
        assert!(checked.authorities.iter().all(|a| !a.had));
        assert_eq!(checked.available, ["job-git-ssh"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_machine_that_names_no_routes_file_has_no_authorities() {
        let job = domain("job", &[("job-git-ssh", "ssh")]);
        let e = environment(Some(&job), &[("PATH".into(), "/bin".into())]);
        assert!(e.given.is_empty());
        assert_eq!(e.missing.len(), 1);
        assert_eq!(get(&e.env, NAME), Some("job"));
    }

    #[test]
    fn routes_falls_back_to_machine_json_when_env_var_is_unset() {
        let (dir, _) = machine("machine-json");
        let routes_file = dir.join("routes.json");
        let home = dir.join("home");
        let cfg_dir = home.join(".config/provable");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("machine.json"),
            serde_json::json!({
                "schema": "provable.machine.v1",
                "authorities": routes_file,
            })
            .to_string(),
        )
        .unwrap();

        // 1. HOME/.config/provable/machine.json fallback without PROVABLE_AUTHORITIES.
        let env_home = vec![
            ("PATH".into(), "/bin".into()),
            ("HOME".into(), home.to_string_lossy().into_owned()),
        ];
        let job = domain("job", &[("job-git-ssh", "ssh")]);
        let checked = check(&job, &env_home);
        assert!(checked.authorities[0].had, "{:?}", checked.authorities);
        assert_eq!(checked.available, ["job-git-ssh"]);
        let env_out = environment(Some(&job), &env_home);
        assert_eq!(env_out.given.len(), 1);
        assert!(env_out.missing.is_empty());

        // 2. XDG_CONFIG_HOME/provable/machine.json takes precedence over HOME/.config.
        let xdg = dir.join("xdg");
        std::fs::create_dir_all(xdg.join("provable")).unwrap();
        std::fs::write(
            xdg.join("provable/machine.json"),
            serde_json::json!({
                "schema": "provable.machine.v1",
                "authorities": routes_file,
            })
            .to_string(),
        )
        .unwrap();
        let env_xdg = vec![
            ("XDG_CONFIG_HOME".into(), xdg.to_string_lossy().into_owned()),
            (
                "HOME".into(),
                dir.join("empty-home").to_string_lossy().into_owned(),
            ),
        ];
        assert!(routes(&env_xdg).is_ok());
        assert!(check(&job, &env_xdg).authorities[0].had);

        // 3. Explicit PROVABLE_AUTHORITIES overrides machine.json.
        let env_override = vec![
            ("HOME".into(), home.to_string_lossy().into_owned()),
            (
                ROUTES.into(),
                dir.join("does-not-exist.json")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ];
        let err = routes(&env_override).unwrap_err();
        assert!(err.contains("does-not-exist.json"), "{err}");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_named_routes_file_is_an_error_not_an_empty_list() {
        let dir = std::env::temp_dir().join(format!("nc-domain-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let missing_routes = dir.join("missing-routes.json");
        let home = dir.join("home");
        let cfg_dir = home.join(".config/provable");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("machine.json"),
            serde_json::json!({
                "schema": "provable.machine.v1",
                "authorities": missing_routes,
            })
            .to_string(),
        )
        .unwrap();

        let env_from_machine = vec![("HOME".into(), home.to_string_lossy().into_owned())];
        let err = routes(&env_from_machine).unwrap_err();
        assert!(err.contains("missing-routes.json"), "{err}");

        let job = domain("job", &[("job-git-ssh", "ssh")]);
        let checked = check(&job, &env_from_machine);
        assert!(!checked.authorities[0].had);
        assert!(
            checked.authorities[0]
                .detail
                .contains("missing-routes.json"),
            "expected routes read error, got: {}",
            checked.authorities[0].detail
        );
        assert!(
            !checked.authorities[0].detail.contains("it has []"),
            "must not silently fall back to empty routes: {}",
            checked.authorities[0].detail
        );

        let run_env = environment(Some(&job), &env_from_machine);
        assert!(run_env.given.is_empty());
        assert_eq!(run_env.missing.len(), 1);
        assert!(run_env.missing[0].contains("missing-routes.json"));

        // Also surface malformed machine.json as an explicit error.
        std::fs::write(cfg_dir.join("machine.json"), "{not json").unwrap();
        let bad_err = routes(&env_from_machine).unwrap_err();
        assert!(bad_err.contains("machine.json"), "{bad_err}");

        std::fs::remove_dir_all(dir).unwrap();
    }
}
