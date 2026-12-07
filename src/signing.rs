//! `makiwm setup --sign`: sign makiwm.app with a local certificate so macOS keeps its
//! permissions across upgrades.
//!
//! Releases are ad-hoc signed (no paid Apple Developer ID). macOS ties Accessibility and Input
//! Monitoring to the app's code signature, and an ad-hoc signature changes with every build, so
//! every upgrade loses them. Signed with the same certificate each time, the app keeps them.
//! This creates a self-signed Code Signing certificate, `makiwm-cert`, in the login keychain if
//! it's missing, and re-signs the app with it. The Homebrew Cask re-signs with the same
//! certificate on upgrade, as long as Homebrew still runs its `postflight` hook.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

pub const CERT_NAME: &str = "makiwm-cert";
const BUNDLE_ID: &str = "dev.chauveau.makiwm";
const DEFAULT_APP: &str = "/Applications/makiwm.app";

const CERT_CONFIG: &str = "\
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = makiwm-cert
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
";

pub fn run(app: Option<PathBuf>) -> Result<()> {
    let app = app
        .or_else(running_app_bundle)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_APP));
    if !app.join("Contents/Info.plist").exists() {
        bail!(
            "{} isn't an app bundle; pass the app with --app /path/to/makiwm.app",
            app.display()
        );
    }

    match identity_state()? {
        IdentityState::Valid => println!("[ok] Certificate \"{CERT_NAME}\" found"),
        IdentityState::Untrusted => {
            println!("Certificate \"{CERT_NAME}\" exists but isn't trusted for code signing.");
            trust_existing()?;
        }
        IdentityState::Missing => create_identity()?,
    }

    let was_signed_by_cert = signing_authority(&app).as_deref() == Some(CERT_NAME);
    println!("Signing {} ...", app.display());
    println!("  (macOS may ask once to let codesign use the key: choose \"Always Allow\")");
    let status = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--deep",
            "--sign",
            CERT_NAME,
            "--identifier",
            BUNDLE_ID,
        ])
        .arg(&app)
        .status()
        .context("running codesign")?;
    if !status.success() {
        bail!("codesign failed ({status})");
    }
    match signing_authority(&app) {
        Some(name) if name == CERT_NAME => println!("[ok] Signed with \"{CERT_NAME}\""),
        other => bail!("the app is signed by {other:?} instead of {CERT_NAME:?}"),
    }

    if was_signed_by_cert {
        println!("\nNothing else to do: the app kept the same signature, so permissions stay.");
    } else {
        println!(
            "\nThe signature changed, so macOS asks for Accessibility and Input Monitoring one\n\
             last time. Run `makiwm setup` (or re-enable makiwm in System Settings → Privacy &\n\
             Security), then restart makiwm. Upgrades keep them from now on."
        );
    }
    println!(
        "If an upgrade ever resets the permissions again (Homebrew stopped re-signing), run\n\
         `makiwm setup --sign` after upgrading."
    );
    Ok(())
}

/// The bundle this binary runs from, if it's inside one (`…/makiwm.app/Contents/MacOS/makiwm`).
fn running_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

#[derive(Debug, PartialEq, Eq)]
enum IdentityState {
    Valid,
    Untrusted,
    Missing,
}

fn find_identity(valid_only: bool) -> Result<bool> {
    let mut cmd = Command::new("/usr/bin/security");
    cmd.arg("find-identity");
    if valid_only {
        cmd.arg("-v");
    }
    let out = cmd
        .args(["-p", "codesigning"])
        .stderr(Stdio::null())
        .output()
        .context("running security find-identity")?;
    Ok(lists_identity(&String::from_utf8_lossy(&out.stdout)))
}

fn lists_identity(find_identity_output: &str) -> bool {
    find_identity_output.contains(&format!("\"{CERT_NAME}\""))
}

fn identity_state() -> Result<IdentityState> {
    Ok(if find_identity(true)? {
        IdentityState::Valid
    } else if find_identity(false)? {
        IdentityState::Untrusted
    } else {
        IdentityState::Missing
    })
}

/// Creates the certificate and private key with LibreSSL, imports them into the login keychain
/// (letting codesign use the key) and trusts the certificate for code signing.
fn create_identity() -> Result<()> {
    println!("Creating the self-signed code signing certificate \"{CERT_NAME}\"...");
    let dir = TempDir::new()?;
    let identity = make_identity(&dir.0)?;
    import_identity(&identity, &login_keychain()?)?;
    println!("[ok] Certificate added to the login keychain");
    trust(&identity.cert)
}

/// A certificate and its private key, packaged for `security import`.
struct NewIdentity {
    cert: PathBuf,
    p12: PathBuf,
    password: String,
}

/// Generates the certificate and key in `dir` (a private temporary directory).
fn make_identity(dir: &Path) -> Result<NewIdentity> {
    let cnf = dir.join("cert.cnf");
    let key = dir.join("key.pem");
    let cert = dir.join("cert.pem");
    let p12 = dir.join("identity.p12");
    std::fs::write(&cnf, CERT_CONFIG)?;

    run_quiet(
        Command::new("/usr/bin/openssl")
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "3650",
            ])
            .arg("-config")
            .arg(&cnf)
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&cert),
        "creating the certificate",
    )?;
    // The PKCS#12 bundle only exists for a moment in a private directory; the password just
    // satisfies `security import`.
    let password = format!("makiwm-{}", std::process::id());
    run_quiet(
        Command::new("/usr/bin/openssl")
            .args(["pkcs12", "-export", "-name", CERT_NAME])
            .arg("-inkey")
            .arg(&key)
            .arg("-in")
            .arg(&cert)
            .arg("-out")
            .arg(&p12)
            .arg("-passout")
            .arg(format!("pass:{password}")),
        "packaging the certificate",
    )?;
    Ok(NewIdentity {
        cert,
        p12,
        password,
    })
}

/// Imports the identity, letting codesign use the key without asking each time.
fn import_identity(identity: &NewIdentity, keychain: &str) -> Result<()> {
    run_quiet(
        Command::new("/usr/bin/security")
            .arg("import")
            .arg(&identity.p12)
            .args([
                "-k",
                keychain,
                "-P",
                &identity.password,
                "-T",
                "/usr/bin/codesign",
            ]),
        "importing the certificate into the keychain",
    )
}

fn trust_existing() -> Result<()> {
    let dir = TempDir::new()?;
    let cert = dir.0.join("cert.pem");
    let out = Command::new("/usr/bin/security")
        .args(["find-certificate", "-c", CERT_NAME, "-p"])
        .output()
        .context("running security find-certificate")?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!("couldn't read the existing \"{CERT_NAME}\" certificate");
    }
    std::fs::write(&cert, out.stdout)?;
    trust(&cert)
}

fn trust(cert: &Path) -> Result<()> {
    println!("Trusting it for code signing (macOS asks for your password)...");
    let status = Command::new("/usr/bin/security")
        .args([
            "add-trusted-cert",
            "-r",
            "trustRoot",
            "-p",
            "codeSign",
            "-k",
        ])
        .arg(login_keychain()?)
        .arg(cert)
        .status()
        .context("running security add-trusted-cert")?;
    if !status.success() {
        bail!("trusting the certificate failed or was cancelled ({status})");
    }
    if identity_state()? != IdentityState::Valid {
        bail!("\"{CERT_NAME}\" still isn't a valid code signing identity");
    }
    println!("[ok] Certificate trusted for code signing");
    Ok(())
}

fn login_keychain() -> Result<String> {
    let home = std::env::var("HOME").context("HOME isn't set")?;
    Ok(format!("{home}/Library/Keychains/login.keychain-db"))
}

/// Who signed the app: the first `Authority=` line of `codesign -dvv`, if any.
fn signing_authority(app: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/codesign")
        .arg("-dvv")
        .arg(app)
        .output()
        .ok()?;
    parse_authority(&String::from_utf8_lossy(&out.stderr))
}

fn parse_authority(codesign_output: &str) -> Option<String> {
    codesign_output
        .lines()
        .find_map(|l| l.strip_prefix("Authority="))
        .map(str::to_owned)
}

fn run_quiet(cmd: &mut Command, what: &str) -> Result<()> {
    let out = cmd.output().with_context(|| what.to_owned())?;
    if !out.status.success() {
        bail!(
            "{what} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// A private temporary directory, removed with everything in it when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path = std::env::temp_dir().join(format!(
            "makiwm-sign-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .context("creating a temporary directory")?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_identity_in_security_output() {
        let listed = "  1) 51189A75AFE3FC09F23DF1401D19E95D68DD3F9F \"makiwm-cert\"\n     1 valid identities found\n";
        assert!(lists_identity(listed));
        assert!(!lists_identity("     0 valid identities found\n"));
        assert!(!lists_identity("  1) ABC \"makiwm-cert-old\"\n"));
    }

    #[test]
    fn reads_the_signing_authority() {
        let out = "Executable=/Applications/makiwm.app/Contents/MacOS/makiwm\nIdentifier=dev.chauveau.makiwm\nAuthority=makiwm-cert\nTeamIdentifier=not set\n";
        assert_eq!(parse_authority(out).as_deref(), Some("makiwm-cert"));
        assert_eq!(parse_authority("Signature=adhoc\n"), None);
    }

    #[test]
    fn temp_dir_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.0.clone();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        drop(dir);
        assert!(!path.exists());
    }

    /// Creates an identity in a throwaway keychain and signs a bundle with it. Ignored by
    /// default because it creates (and deletes) a keychain: `cargo test -- --ignored signs`.
    #[test]
    #[ignore]
    fn signs_with_a_new_identity_in_a_temporary_keychain() {
        let dir = TempDir::new().unwrap();
        let keychain = dir.0.join("test.keychain-db");
        let kc = keychain.to_str().unwrap();
        let security = |args: &[&str]| {
            let ok = Command::new("/usr/bin/security")
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "security {args:?} failed");
        };
        security(&["create-keychain", "-p", "test", kc]);
        security(&["unlock-keychain", "-p", "test", kc]);

        let result = (|| -> Result<()> {
            let identity = make_identity(&dir.0)?;
            import_identity(&identity, kc)?;
            let listed = Command::new("/usr/bin/security")
                .args(["find-identity", "-p", "codesigning", kc])
                .output()?;
            assert!(lists_identity(&String::from_utf8_lossy(&listed.stdout)));

            let app = dir.0.join("Test.app");
            std::fs::create_dir_all(app.join("Contents/MacOS"))?;
            std::fs::copy("/usr/bin/true", app.join("Contents/MacOS/Test"))?;
            std::fs::write(
                app.join("Contents/Info.plist"),
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
                 <key>CFBundleExecutable</key><string>Test</string></dict></plist>",
            )?;
            let status = Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", CERT_NAME, "--keychain", kc])
                .arg(&app)
                .status()?;
            assert!(status.success());
            assert_eq!(signing_authority(&app).as_deref(), Some(CERT_NAME));
            Ok(())
        })();
        security(&["delete-keychain", kc]);
        result.unwrap();
    }
}
