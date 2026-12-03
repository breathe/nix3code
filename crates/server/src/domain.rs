//! What an authorization domain gives an agent to run with (`docs/decisions.md`,
//! "Authorization domains").
//!
//! An ambient domain's agents run with the login shell's environment, as every agent did
//! before domains. Any other domain has a directory of its own, `<home>/domains/<id>`, and
//! its agents are pointed at that for SSH, Git, GitHub and the clouds, with the login
//! shell's own credentials taken out of their environment. This keeps one party's
//! credentials out of another's work by default; it is not a wall, since every agent still
//! runs as the same user and can read that user's files.

use std::path::{Path, PathBuf};

use nc_protocol::Domain;

/// The variable an agent can read to know its domain.
pub const NAME: &str = "NIX_CODE_DOMAIN";

pub fn dir(home: &Path, id: &str) -> PathBuf {
    home.join("domains").join(id)
}

/// Variables that carry or point at the login shell's credentials. Names ending in `_` are
/// prefixes.
const AMBIENT: &[&str] = &[
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_CONFIG_GLOBAL",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GH_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GH_CONFIG_DIR",
    "GITHUB_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "KUBECONFIG",
    "AWS_",
    "CLOUDSDK_",
    "AZURE_",
    "TF_VAR_",
];

fn ambient(name: &str) -> bool {
    AMBIENT.iter().any(|a| match a.strip_suffix('_') {
        Some(_) => name.starts_with(a),
        None => name == *a,
    })
}

/// What the domain's directory stands in for, as (variable, path under the directory).
const OWN: &[(&str, &str)] = &[
    ("GH_CONFIG_DIR", "gh"),
    ("CLOUDSDK_CONFIG", "gcloud"),
    ("AWS_CONFIG_FILE", "aws/config"),
    ("AWS_SHARED_CREDENTIALS_FILE", "aws/credentials"),
    ("KUBECONFIG", "kube/config"),
    ("GIT_CONFIG_GLOBAL", "gitconfig"),
];

/// The environment a thread's agent runs with: the login shell's, with the domain's own
/// credentials in place of the shell's unless the domain is ambient (or there is none).
pub fn env(
    home: &Path,
    domain: Option<&Domain>,
    shell: &[(String, String)],
) -> Vec<(String, String)> {
    let Some(domain) = domain else {
        return shell.to_vec();
    };
    let mut env: Vec<(String, String)> = shell.to_vec();
    env.retain(|(k, _)| k != NAME);
    env.push((NAME.into(), domain.name.clone()));
    if domain.ambient {
        return env;
    }
    env.retain(|(k, _)| !ambient(k));
    let dir = dir(home, &domain.id);
    for (name, path) in OWN {
        env.push((
            (*name).into(),
            dir.join(path).to_string_lossy().into_owned(),
        ));
    }
    env.push((
        "GIT_SSH_COMMAND".into(),
        format!("ssh -F '{}'", dir.join("ssh/config").display()),
    ));
    env
}

/// Make the domain's directory: private, with an SSH configuration that offers only the
/// domain's own key (`ssh/id_ed25519`, made by whoever sets the domain up) and a Git
/// configuration to fill in. Nothing already there is replaced.
pub fn prepare(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for sub in ["ssh", "aws", "kube", "gh", "gcloud"] {
        std::fs::create_dir_all(dir.join(sub))?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(dir.join("ssh"), std::fs::Permissions::from_mode(0o700))?;
    let ssh = dir.join("ssh");
    let config = ssh.join("config");
    if !config.exists() {
        std::fs::write(
            &config,
            format!(
                "Host *\n  IdentitiesOnly yes\n  IdentityAgent none\n  IdentityFile {}\n  UserKnownHostsFile {}\n",
                ssh.join("id_ed25519").display(),
                ssh.join("known_hosts").display(),
            ),
        )?;
    }
    let git = dir.join("gitconfig");
    if !git.exists() {
        std::fs::write(&git, "")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell() -> Vec<(String, String)> {
        [
            ("PATH", "/bin"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("AWS_PROFILE", "mine"),
            ("GH_TOKEN", "t"),
            ("EDITOR", "vi"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn domain(ambient: bool) -> Domain {
        Domain {
            id: "d1".into(),
            name: "employer".into(),
            roots: vec![],
            ambient,
        }
    }

    fn get<'a>(env: &'a [(String, String)], k: &str) -> Option<&'a str> {
        env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn no_domain_and_an_ambient_one_keep_the_shell_environment() {
        let home = Path::new("/h");
        assert_eq!(env(home, None, &shell()), shell());
        let e = env(home, Some(&domain(true)), &shell());
        assert_eq!(get(&e, "SSH_AUTH_SOCK"), Some("/tmp/agent"));
        assert_eq!(get(&e, NAME), Some("employer"));
    }

    #[test]
    fn a_domain_of_its_own_sees_its_credentials_and_not_the_shells() {
        let e = env(Path::new("/h"), Some(&domain(false)), &shell());
        for gone in ["SSH_AUTH_SOCK", "AWS_PROFILE", "GH_TOKEN"] {
            assert_eq!(get(&e, gone), None, "{gone}");
        }
        assert_eq!(get(&e, "PATH"), Some("/bin"));
        assert_eq!(get(&e, "EDITOR"), Some("vi"));
        assert_eq!(get(&e, "GH_CONFIG_DIR"), Some("/h/domains/d1/gh"));
        assert_eq!(
            get(&e, "AWS_SHARED_CREDENTIALS_FILE"),
            Some("/h/domains/d1/aws/credentials")
        );
        assert_eq!(
            get(&e, "GIT_SSH_COMMAND"),
            Some("ssh -F '/h/domains/d1/ssh/config'")
        );
    }

    #[test]
    fn preparing_a_directory_keeps_what_is_there() {
        let tmp = std::env::temp_dir().join(format!("nc-domain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        prepare(&tmp).unwrap();
        let config = tmp.join("ssh/config");
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .contains("IdentitiesOnly yes")
        );
        std::fs::write(&config, "mine").unwrap();
        prepare(&tmp).unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "mine");
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
