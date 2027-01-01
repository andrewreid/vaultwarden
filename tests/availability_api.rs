//! Checks what code outside of `src/availability.rs` can't write.
//! Cargo doesn't run `compile_fail` examples of a binary, so this compiles the module with each snippet next to it.

use std::{env, fs, path::Path, process::Command};

const MODULE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/availability.rs");

/// The little that the module needs from elsewhere.
const ROCKET: &str = "
pub mod http {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct Status;
    #[allow(non_upper_case_globals)]
    impl Status {
        pub const BadRequest: Self = Self;
        pub const ServiceUnavailable: Self = Self;
    }
}";

/// Compiles without linking, and returns what the compiler said if it failed.
fn compile(dir: &Path, name: &str, source: &str, args: &[&str]) -> Result<(), String> {
    let file = dir.join(format!("{name}.rs"));
    fs::write(&file, source).unwrap();
    let output = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--edition=2024", "--crate-type=lib", "--emit=metadata", "--crate-name", name, "--out-dir"])
        .arg(dir)
        .args(args)
        .arg(&file)
        .output()
        .expect("rustc can't be run");
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

#[test]
fn callers_cannot_skip_facts_or_proofs() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("availability_api_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    compile(&dir, "rocket", ROCKET, &[]).unwrap();
    let rocket = format!("rocket={}", dir.join("librocket.rmeta").display());

    let check = |name: &str, body: &str| {
        let source = format!(
            "#![allow(dead_code)]
            #[path = {MODULE:?}]
            mod availability;
            mod provider {{
                pub(crate) enum Capability {{}}
            }}
            use availability::*;
            fn caller(factor: Fact, mail: Fact, verified: Keys) {{ {body} }}"
        );
        compile(&dir, name, &source, &["--extern", &rocket])
    };

    // The same things in the way that is meant, so that the failures below are due to what they try
    check(
        "allowed",
        "let _ = [Operation::login(factor, mail), Operation::passkey(mail), Operation::UserDel(Proof::OneTimeCode)];
        let _ = Operation::Unresolved(Unresolved::Invite);
        let _ = Evidence::new(Standing::Admitted, verified, &[Feature::Push]);
        if let Operation::Login(login) = Operation::login(factor, mail) { let _ = Operation::Login(login); }",
    )
    .unwrap();

    for (name, error, body) in [
        // Name a branch
        ("named_operation", "E0599", "let _ = Operation::LoginPlain;"),
        ("named_branch", "E0603", "let _ = availability::LoginBranch::LoginPlain;"),
        // Move what the facts selected to another branch
        (
            "moved_marker",
            "E0599",
            "if let Operation::Login(login) = Operation::login(factor, mail) { let _ = Operation::LoginPlain(login); }",
        ),
        (
            "replaced_branch",
            "E0616",
            "if let Operation::Login(mut login) = Operation::login(factor, mail) { login.0 = todo!(); }",
        ),
        ("created_login", "E0423", "let _ = Operation::Login(Login(todo!()));"),
        // Leave out the proof, or make up evidence
        ("omitted_proof", "E0308", "let _: Operation = Operation::UserDel;"),
        (
            "created_evidence",
            "E0451",
            "let evidence = Evidence::new(Standing::Admitted, verified, &[]);
            let _ = Evidence { unused: verified, ..evidence };",
        ),
    ] {
        let message = check(name, body).expect_err(name);
        assert!(message.contains(&format!("error[{error}]")), "{name} fails for another reason:\n{message}");
        assert_eq!(message.matches("error[").count(), 1, "{name} has more than one error:\n{message}");
    }

    fs::remove_dir_all(&dir).unwrap();
}
