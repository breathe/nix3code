//! What an authorization domain gives an agent to run with (`docs/decisions.md`,
//! "Authorization domains").
//!
//! A domain names the credentials its agents are given, each an **authority** the machine
//! has under that name (provable's trust model: a machine's routes file says how each is
//! had, and nothing is found by itself). An agent of a domain starts with nothing of the
//! login shell's for any family of tools provable knows, and then with the domain's
//! authorities, each in the form its tools read. This is a guard against accidents, not a
//! wall: every agent runs as the same user and can read that user's files.

use std::path::PathBuf;

use nc_protocol::wire::ops;
use nc_protocol::{Domain, DomainAuthority};
use provable_trust::{Acquired, Delivery, Given, Routes};

/// The variable an agent can read to know its domain.
pub const NAME: &str = "NIX_CODE_DOMAIN";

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

/// The machine's routes, from the file the environment names. None named: no routes, so no
/// authority is had.
pub fn routes(env: &[(String, String)]) -> Result<Routes, String> {
    match env.iter().find(|(k, _)| k == ROUTES) {
        Some((_, file)) if !file.is_empty() => {
            if file.contains('=') {
                return Err(format!(
                    "{ROUTES} must name the machine's routes file, not routes themselves"
                ));
            }
            Routes::read(&PathBuf::from(file))
        }
        _ => Ok(Routes::default()),
    }
}

/// That an authority may be given to a domain's agents: it is for a family of tools, and
/// the machine has it in the domain of the same name. A route of another party's is never
/// given, whatever it is called.
fn belongs(
    domain: &Domain,
    authority: &DomainAuthority,
    routed: Option<&str>,
) -> Result<(), String> {
    if delivery(&authority.family).is_none() {
        return Err(format!("{} is not a family of tools", authority.family));
    }
    match routed {
        Some(d) if d == domain.name => Ok(()),
        Some(other) => Err(format!(
            "the authority {} belongs to the domain {other}",
            authority.name
        )),
        None => Err(format!(
            "the authority {} belongs to no domain on this machine",
            authority.name
        )),
    }
}

/// One of a domain's authorities as this machine has it, or why it has not.
pub fn acquire(
    routes: &Routes,
    domain: &Domain,
    authority: &DomainAuthority,
) -> Result<Acquired, String> {
    let acquired = routes
        .acquire(&authority.name)
        .map_err(|refusal| refusal.to_string())?;
    belongs(domain, authority, acquired.domain.as_deref())?;
    Ok(acquired)
}

/// Whether the machine has each of a domain's authorities, and which it has for the domain.
pub fn check(domain: &Domain, env: &[(String, String)]) -> ops::DomainChecked {
    let routes = routes(env);
    let authorities = domain
        .authorities
        .iter()
        .map(|a| {
            // Asked without using it: nothing is unsealed and no hardware is asked.
            let had = routes.as_ref().map_err(Clone::clone).and_then(|r| {
                let had = r.check(&a.name).map_err(|refusal| refusal.to_string())?;
                belongs(domain, a, had.domain.as_deref())?;
                Ok(had)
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
                .filter(|(_, route)| route.domain.as_deref() == Some(domain.name.as_str()))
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
/// authority, by name and chain, never its content). A thread in no domain runs with the
/// login shell's environment, as every thread did before domains. A thread in a domain
/// loses the shell's credentials and gets the domain's authorities that the machine has;
/// one it has not is left out and said in `missing`.
pub struct Environment {
    pub env: Vec<(String, String)>,
    pub given: Vec<String>,
    pub missing: Vec<String>,
    /// The authorities as had. A sealed one is a private file that exists only while this
    /// is kept, so whoever starts the agent keeps it until the agent has ended.
    pub held: Vec<Acquired>,
}

pub fn environment(domain: Option<&Domain>, shell: &[(String, String)]) -> Environment {
    let Some(domain) = domain else {
        return Environment {
            env: shell.to_vec(),
            given: vec![],
            missing: vec![],
            held: vec![],
        };
    };
    let routes = routes(shell);
    let mut acquired = Vec::new();
    let mut missing = Vec::new();
    for authority in &domain.authorities {
        let had = routes
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|r| acquire(r, domain, authority));
        match (had, delivery(&authority.family)) {
            (Ok(a), Some(d)) => acquired.push((a, d)),
            (Err(why), _) => missing.push(format!("{}: {why}", authority.name)),
            (Ok(_), None) => {}
        }
    }
    let given: Vec<Given> = acquired
        .iter()
        .map(|(acquired, delivery)| Given {
            acquired,
            delivery: *delivery,
        })
        .collect();
    let base = shell
        .iter()
        .filter(|(k, _)| k != NAME && k != ROUTES)
        .cloned();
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
    fn a_thread_in_no_domain_keeps_the_shell_environment() {
        let (dir, shell) = machine("none");
        let e = environment(None, &shell);
        assert_eq!(e.env, shell);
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
}
