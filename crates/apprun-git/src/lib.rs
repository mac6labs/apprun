use anyhow::{anyhow, Result};
use git2::{Cred, FetchOptions, RemoteCallbacks, Repository};
use std::path::Path;
use tracing::info;

#[derive(Debug, Clone, Copy, Default)]
pub struct GitService;

#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub sha: String,
    pub message: String,
    pub author: String,
    pub timestamp: i64,
}

/// Says what to check, without repeating the URL, which may hold a password.
fn clone_problem(error: &git2::Error) -> String {
    let message = error.message();
    let refused = matches!(error.code(), git2::ErrorCode::Auth | git2::ErrorCode::NotFound)
        || ["401", "403", "404", "authentication", "credential"].iter().any(|v| message.contains(v));
    if refused {
        "The repository can't be read. Check its URL, and that AppRun has access to it.".into()
    } else if matches!(error.class(), git2::ErrorClass::Net) {
        "The Git server can't be reached.".into()
    } else {
        "The repository couldn't be cloned.".into()
    }
}

impl GitService {
    pub fn new() -> Self {
        Self
    }

    /// Generate SSH key pair (RSA 4096)
    /// Returns (public_key_openssh, private_key_pem)
    pub fn generate_deploy_key() -> Result<(String, String)> {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        use rsa::PrivateKey;
        use rsa::traits::PublicKeyParts;

        // Generate 4096-bit RSA key
        let private_key = PrivateKey::new(&mut rand::rng(), 4096)
            .map_err(|e| anyhow!("Failed to generate private key: {}", e))?;

        // Encode private key as PEM (PKCS#8 format for git2)
        let private_pem = private_key
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|e| anyhow!("Failed to encode private key: {}", e))?;

        // Convert public key to OpenSSH format manually
        // OpenSSH format: "ssh-rsa " + base64(length+type+length+e+length+n)
        let shortest = |bytes: Box<[u8]>| -> Vec<u8> { bytes.iter().copied().skip_while(|b| *b == 0).collect() };
        let mut e_bytes = shortest(private_key.e().to_be_bytes());
        let mut n_bytes = shortest(private_key.n().to_be_bytes());

        // SSH wire format: if MSB is set, prepend 0x00 to indicate positive number
        if e_bytes.first().is_some_and(|&b| b & 0x80 != 0) {
            e_bytes.insert(0, 0x00);
        }
        if n_bytes.first().is_some_and(|&b| b & 0x80 != 0) {
            n_bytes.insert(0, 0x00);
        }

        // Build the SSH wire format
        let mut key_data = Vec::new();

        // Add algorithm name "ssh-rsa"
        let algo = b"ssh-rsa";
        key_data.extend_from_slice(&(algo.len() as u32).to_be_bytes());
        key_data.extend_from_slice(algo);

        // Add exponent (e)
        key_data.extend_from_slice(&(e_bytes.len() as u32).to_be_bytes());
        key_data.extend_from_slice(&e_bytes);

        // Add modulus (n)
        key_data.extend_from_slice(&(n_bytes.len() as u32).to_be_bytes());
        key_data.extend_from_slice(&n_bytes);

        // Base64 encode and prepend "ssh-rsa "
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&key_data);
        let public_ssh = format!("ssh-rsa {} ployer-deploy-key", encoded);

        Ok((public_ssh, private_pem.to_string()))
    }

    /// Clone a repository with optional SSH key authentication
    pub fn clone_repo(
        &self,
        url: &str,
        dest: &Path,
        branch: &str,
        private_key: Option<&str>,
    ) -> Result<()> {
        self.clone_authenticated(url, dest, branch, private_key, None)
    }

    /// Clone with libgit2 certificate verification and an optional HTTPS token.
    pub fn clone_authenticated(&self, url: &str, dest: &Path, reference: &str, private_key: Option<&str>, token: Option<&str>) -> Result<()> {
        let mut callbacks = RemoteCallbacks::new();
        if let Some(key) = private_key {
            callbacks.credentials(move |_url, username, _| Cred::ssh_key_from_memory(username.unwrap_or("git"), None, key, None));
        } else if let Some(token) = token {
            callbacks.credentials(move |_url, username, _| Cred::userpass_plaintext(username.unwrap_or("x-access-token"), token));
        }
        let mut fetch = FetchOptions::new();
        fetch.remote_callbacks(callbacks);
        let repo = git2::build::RepoBuilder::new().fetch_options(fetch).clone(url, dest).map_err(|e| anyhow!(clone_problem(&e)))?;
        let object = repo.revparse_single(&format!("refs/remotes/origin/{reference}"))
            .or_else(|_| repo.revparse_single(&format!("refs/tags/{reference}")))
            .map_err(|_| anyhow!("The repository has no branch or tag named \"{reference}\"."))?;
        let commit = object.peel_to_commit()?;
        repo.checkout_tree(commit.as_object(), Some(git2::build::CheckoutBuilder::default().force()))?;
        repo.set_head_detached(commit.id())?;
        Ok(())
    }

    /// Pull latest changes from remote
    pub fn pull_latest(&self, repo_path: &Path, branch: &str, private_key: Option<&str>) -> Result<()> {
        info!("Pulling latest changes for branch {} at {:?}", branch, repo_path);

        let repo = Repository::open(repo_path)?;

        // Set up callbacks for authentication
        let mut callbacks = RemoteCallbacks::new();


        if let Some(key) = private_key {
            let key_owned = key.to_string();
            callbacks.credentials(move |_url, username_from_url, _allowed_types| {
                Cred::ssh_key_from_memory(
                    username_from_url.unwrap_or("git"),
                    None,
                    &key_owned,
                    None,
                )
            });
        }

        let mut fetch_options = FetchOptions::new();
        fetch_options.remote_callbacks(callbacks);

        // Fetch from remote
        let mut remote = repo.find_remote("origin")?;
        remote.fetch(&[branch], Some(&mut fetch_options), None)?;

        // Fast-forward merge
        let fetch_head = repo.find_reference("FETCH_HEAD")?;
        let fetch_commit = repo.reference_to_annotated_commit(&fetch_head)?;

        let analysis = repo.merge_analysis(&[&fetch_commit])?;

        if analysis.0.is_up_to_date() {
            info!("Already up to date");
        } else if analysis.0.is_fast_forward() {
            // Fast-forward merge
            let refname = format!("refs/heads/{}", branch);
            let mut reference = repo.find_reference(&refname)?;
            reference.set_target(fetch_commit.id(), "Fast-forward")?;
            repo.set_head(&refname)?;
            repo.checkout_head(Some(git2::build::CheckoutBuilder::default().force()))?;
            info!("Fast-forwarded to latest commit");
        } else {
            return Err(anyhow!("Cannot fast-forward, manual merge required"));
        }

        Ok(())
    }

    /// Get the latest commit information
    pub fn get_latest_commit(&self, repo_path: &Path) -> Result<CommitInfo> {
        let repo = Repository::open(repo_path)?;
        let head = repo.head()?;
        let commit = head.peel_to_commit()?;

        // Extract values before commit goes out of scope
        let sha = commit.id().to_string();
        let message = commit.message().unwrap_or("").to_string();
        let author = commit.author().name().unwrap_or("Unknown").to_string();
        let timestamp = commit.time().seconds();

        Ok(CommitInfo {
            sha,
            message,
            author,
            timestamp,
        })
    }

    /// Checkout a specific branch
    pub fn checkout_branch(&self, repo_path: &Path, branch: &str) -> Result<()> {
        info!("Checking out branch {} at {:?}", branch, repo_path);

        let repo = Repository::open(repo_path)?;

        // Find the branch reference
        let refname = format!("refs/heads/{}", branch);
        let _reference = repo.find_reference(&refname)?;

        // Checkout the branch
        repo.set_head(&refname)?;
        repo.checkout_head(Some(git2::build::CheckoutBuilder::default().force()))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn can_clone_over_https_and_ssh() {
        let version = git2::Version::get();
        assert!(version.https() && version.ssh());
    }
}
