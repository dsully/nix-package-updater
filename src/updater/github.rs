use indicatif::ProgressBar;
use rootcause::Result;

use crate::Config;
use crate::clients::GitHubClient;
use crate::clients::nix::Nix;
use crate::nix::ast::Ast;
use crate::package::Package;
use crate::updater::{Updater, normalize_version};

pub struct GitHubRelease {
    force: bool,
    client: &'static GitHubClient,
}

fn release_asset_filename(package_name: &str, platform_name: &str, attributes: &std::collections::HashMap<String, String>) -> Option<String> {
    attributes.get("filename").cloned().or_else(|| {
        attributes.get("suffix").map(|suffix| {
            let target = if platform_name.split_once('-').is_some_and(|(arch, _)| suffix.starts_with(arch)) {
                suffix.clone()
            } else if let Some((arch, _)) = platform_name.split_once('-') {
                format!("{arch}-{suffix}")
            } else {
                suffix.clone()
            };

            format!("{package_name}-{target}.tar.gz")
        })
    })
}

fn asset_url(template: &str, package_name: &str, version: &str, attributes: &std::collections::HashMap<String, String>) -> String {
    attributes
        .iter()
        .fold(template.replace("${pname}", package_name).replace("${version}", version), |url, (key, value)| {
            url.replace(&format!("${{source.{key}}}"), value)
        })
}

/// The release asset a platform-independent package fetches; `None` when `url` is not a release download.
fn single_asset_url(template: &str, package_name: &str, version: &str) -> Option<String> {
    template
        .contains("/releases/download/")
        .then(|| asset_url(template, package_name, version, &std::collections::HashMap::new()))
}

impl GitHubRelease {
    /// Nix fetchers cannot authenticate, so download the asset here and add it to the store for `requireFile`.
    fn update_required_file(&self, package: &mut Package, mut ast: Ast, tag: &str, version: &str) -> Result<()> {
        let Some(name) = ast
            .get("name")
            .map(|template| asset_url(&template, &package.name, version, &std::collections::HashMap::new()))
        else {
            package.result.failed("requireFile has no name");
            return Ok(());
        };

        if package.dry_run {
            package.result.version(Some(package.version.as_ref()), Some(version));
            return Ok(());
        }

        let Some(bytes) = self.client.release_asset(&package.homepage, tag, &name)? else {
            package.result.failed(format!("Release {tag} has no asset {name}"));
            return Ok(());
        };

        let dir = std::env::temp_dir().join(format!("nix-package-updater-{}-{}", std::process::id(), package.name));
        std::fs::create_dir_all(&dir)?;

        let path = dir.join(&name);
        std::fs::write(&path, bytes)?;

        let new_hash = Nix::add_fixed(&path);
        std::fs::remove_dir_all(&dir)?;

        ast.set("hash", &package.nix_hash, &new_hash?)?;

        package.write(&ast)?;
        package.result.version(Some(package.version.as_ref()), Some(version));

        Ok(())
    }
}

impl Updater for GitHubRelease {
    fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            force: config.force,
            client: GitHubClient::shared()?,
        })
    }

    fn update(&self, package: &mut Package, _pb: Option<&ProgressBar>) -> Result<()> {
        let Some(latest_tag) = self.client.latest_release(&package.homepage)? else {
            package.result.message("No releases found on GitHub - keeping current version");
            return Ok(());
        };

        let latest_version = normalize_version(&package.name, &latest_tag);

        if self.should_skip_update(self.force, &package.version, &latest_version) {
            package.result.up_to_date();
            return Ok(());
        }

        let mut ast = package.ast();

        ast.set("version", &package.version, &latest_version)?;

        if Ast::contains_function_call(&package.ast.syntax(), "requireFile") {
            return self.update_required_file(package, ast, &latest_tag, &latest_version);
        }

        let platform_blocks = ast.platforms();

        if platform_blocks.is_empty() {
            if let Some(url) = ast.get("url").and_then(|template| single_asset_url(&template, &package.name, &latest_version)) {
                let Some(new_hash) = Nix::prefetch_hash(&url)? else {
                    package.result.failed(format!("Failed to get hash for {url}"));
                    return Ok(());
                };

                ast.set("hash", &package.nix_hash, &new_hash)?;
            } else if let Some((new_hash, _)) = Nix::hash_and_rev(&format!("{}/archive/refs/tags/{latest_tag}.tar.gz", package.homepage), None)
                .ok()
                .flatten()
            {
                ast.set("hash", &package.nix_hash, &new_hash)?;
            }
        }

        let url_template = ast.get("url").filter(|url| url.contains("${source."));
        let repo_path = GitHubClient::repo_path(&package.homepage);

        let targets: Vec<(&String, String)> = platform_blocks
            .iter()
            .filter_map(|block| {
                let old_hash = block.attributes.get("hash")?;

                let url = if let Some(template) = &url_template {
                    asset_url(template, &package.name, &latest_version, &block.attributes)
                } else {
                    let filename = release_asset_filename(&package.name, &block.platform_name, &block.attributes)?;
                    format!("https://github.com/{repo_path}/releases/download/{latest_tag}/{filename}")
                };

                Some((old_hash, url))
            })
            .collect();

        let new_hashes: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = targets.iter().map(|(_, url)| s.spawn(|| Nix::prefetch_hash(url))).collect();
            handles.into_iter().map(|h| h.join().expect("prefetch thread panicked")).collect()
        });

        for ((old_hash, url), new_hash) in targets.iter().zip(new_hashes) {
            if let Some(new_hash) = new_hash? {
                ast.set("hash", old_hash, &new_hash)?;
            } else {
                package.result.failed(format!("Failed to get hash for {url}"));
                return Ok(());
            }
        }

        package.write(&ast)?;
        package.result.version(Some(package.version.as_ref()), Some(latest_version.as_ref()));

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{asset_url, release_asset_filename, single_asset_url};

    #[test]
    fn single_asset_url_renders_release_download_template() {
        assert_eq!(
            single_asset_url(
                "https://github.com/skaft-software/octet/releases/download/v${version}/${pname}-${version}.tar.gz",
                "octet-pi-compat",
                "0.10.4"
            )
            .as_deref(),
            Some("https://github.com/skaft-software/octet/releases/download/v0.10.4/octet-pi-compat-0.10.4.tar.gz")
        );
    }

    #[test]
    fn single_asset_url_ignores_source_archives() {
        assert_eq!(single_asset_url("https://github.com/o/r/archive/refs/tags/v${version}.tar.gz", "r", "1.0.0"), None);
    }

    #[test]
    fn asset_url_fills_template_from_platform_attributes() {
        let attributes = HashMap::from([("suffix".to_string(), "darwin-arm64".to_string()), ("hash".to_string(), "sha256-x".to_string())]);

        assert_eq!(
            asset_url(
                "https://github.com/opensec-git/Pi-Bolt/releases/download/bolt-v${version}/${pname}-${source.suffix}.tar.xz",
                "pi-bolt",
                "0.8.5",
                &attributes
            ),
            "https://github.com/opensec-git/Pi-Bolt/releases/download/bolt-v0.8.5/pi-bolt-darwin-arm64.tar.xz"
        );
    }

    #[test]
    fn release_asset_filename_uses_explicit_filename() {
        let attributes = HashMap::from([("filename".to_string(), "tool-linux.tar.gz".to_string())]);

        assert_eq!(release_asset_filename("tool", "x86_64-linux", &attributes).as_deref(), Some("tool-linux.tar.gz"));
    }

    #[test]
    fn release_asset_filename_builds_tarball_name_from_suffix() {
        let attributes = HashMap::from([("suffix".to_string(), "unknown-linux-gnu".to_string())]);

        assert_eq!(
            release_asset_filename("icm", "x86_64-linux", &attributes).as_deref(),
            Some("icm-x86_64-unknown-linux-gnu.tar.gz")
        );
    }
}
