#!/usr/bin/env python3
"""Apply one DB-06 mutant, build it, run the killing test and restore exact source bytes.

Run only in an idle checkout. The PostgreSQL mutant uses the isolated baseline database.
No forge or extra worktree is used.
The final build is restored to production source even when a mutant fails to compile.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
FEATURES = "sqlite,mysql,postgresql"
CIPHERS = "src/api/core/ciphers.rs"
SEND = "src/db/models/send.rs"
MODEL = "src/db/models/cipher.rs"
COLLECTION = "src/db/models/collection.rs"
UNIT_SEND = "stale_send_models_cannot_lose_counts_or_consume_invalid_sends"
UNIT_CIPHER = "cipher_revision_conflicts_use_the_client_millisecond_and_advance_past_clock_skew"

# name, file, exact replacement, test kind, killing test name
MUTANTS = [
    ("ignore-stale-revision", CIPHERS,
     "cipher.updated_at.and_utc().timestamp_millis() != dt.and_utc().timestamp_millis()", "cipher.updated_at.and_utc().timestamp_millis() != dt.and_utc().timestamp_millis() && false", "unit", UNIT_CIPHER),
    ("second-resolution-conflicts", CIPHERS,
     "cipher.updated_at.and_utc().timestamp_millis() != dt.and_utc().timestamp_millis()",
     "cipher.updated_at.and_utc().timestamp() != dt.and_utc().timestamp()", "unit", UNIT_CIPHER),
    ("clock-may-regress", MODEL, "self.updated_at = now.max(", "self.updated_at = now.min(", "unit", UNIT_CIPHER),
    ("edit-overwrites-count", SEND, "    #[diesel(skip_update)]\n", "", "unit", UNIT_SEND),
    ("disabled-counted", SEND, "                .filter(sends::disabled.eq(false))\n", "", "unit", UNIT_SEND),
    ("expired-counted", SEND,
     "                .filter(sends::expiration_date.is_null().or(sends::expiration_date.gt(revision_date)))\n", "", "unit", UNIT_SEND),
    ("deleted-counted", SEND, "                .filter(sends::deletion_date.gt(revision_date))\n", "", "unit", UNIT_SEND),
    ("stale-counter-increment", SEND, "sends::access_count.eq(sends::access_count + 1)",
     "sends::access_count.eq(self.access_count + 1)", "unit", UNIT_SEND),
    ("one-extra-use", SEND, "sends::access_count.nullable().lt(sends::max_access_count)",
     "sends::access_count.nullable().le(sends::max_access_count)", "unit", UNIT_SEND),
    ("ignore-maximum", SEND, "sends::access_count.nullable().lt(sends::max_access_count)",
     "sends::access_count.nullable().ge(sends::max_access_count)", "api", "Send use is at most once"),
    ("bulk-no-transaction", CIPHERS, "conn.transaction(revision_scope, async || {\n        let mut ids = ids;",
     "drop(revision_scope);\n    (async {\n        let mut ids = ids;", "api", "bulk deletion restoration"),
    ("skip-folder-companion", CIPHERS,
     "cipher.move_to_folder(data.folder_id, &headers.user.uuid, conn).await?;",
     "cipher.move_to_folder(None, &headers.user.uuid, conn).await?;", "api", "compound create and edit"),
    ("skip-favorite-companion", CIPHERS,
     "cipher.set_favorite(data.favorite, &headers.user.uuid, conn).await?;",
     "cipher.set_favorite(data.favorite.and(Some(false)), &headers.user.uuid, conn).await?;", "api", "compound create and edit"),
    ("skip-attachment-metadata", CIPHERS,
     "saved_att.save(conn).await?;", "drop(saved_att);", "api", "compound create and edit"),
    ("absent-direct-grant-unfenced", COLLECTION,
     ".select(users_organizations::uuid).for_no_key_update().load::<MembershipId>(conn)",
     ".select(users_organizations::uuid).for_key_share().load::<MembershipId>(conn)",
     "postgres-api", "DB-06 an absent direct grant"),
    ("purge-stale-personal-owner", CIPHERS,
     "&& cipher.is_owned_by_user(&user.uuid)", "&& true",
     "postgres-api", "DB-06 waiting purges"),
    ("purge-revoked-owner", MODEL,
     "member.status == MembershipStatus::Confirmed as i32 && member.atype == super::MembershipType::Owner",
     "member.atype == super::MembershipType::Owner",
     "postgres-api", "DB-06 waiting purges"),
    ("edit-trashed-item", CIPHERS,
     '            if cipher.deleted_at.is_some() {\n                err!("Cipher has been deleted")\n            }',
     "            if false { err!(\"Cipher has been deleted\") }", "api", "revocation and deletion fence later edits"),
]


def main():
    env = dict(os.environ, CARGO_PROFILE_DEV_DEBUG="0", CARGO_BUILD_JOBS="4")
    target = Path(env.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    env["VW_BASELINE_BIN"] = str(target / "debug/vaultwarden")
    originals = {name: (ROOT / name).read_text() for name in {m[1] for m in MUTANTS}}
    chosen = set(sys.argv[1:])
    report = ROOT / "tools/standalone-baseline/compound-mutants.results.json"
    results = [r for r in json.loads(report.read_text()) if r["mutant"] not in chosen] if chosen and report.exists() else []
    with tempfile.TemporaryDirectory(prefix="db06-mutants-") as scratch:
        def run(command, log):
            with (Path(scratch) / log).open("w") as output:
                return subprocess.run(command, cwd=ROOT, env=env, stdout=output, stderr=subprocess.STDOUT, timeout=240).returncode
        try:
            for name, file, old, new, kind, test in MUTANTS:
                if chosen and name not in chosen:
                    continue
                source = originals[file]
                if old not in source:
                    raise RuntimeError(f"{name}: source anchor changed")
                # For the trash guard only mutate put_cipher_impl, preserving share/upload guards.
                if name == "edit-trashed-item":
                    start = source.index("async fn put_cipher_impl(")
                    source = source[:start] + source[start:].replace(old, new, 1)
                else:
                    source = source.replace(old, new, 1)
                (ROOT / file).write_text(source)
                build = run(["cargo", "test" if kind == "unit" else "build", "--features", FEATURES,
                             *(["--bin", "vaultwarden", test] if kind == "unit" else [])], f"{name}.log")
                code = build
                status = "killed" if kind == "unit" and code else "survived"
                if kind in {"api", "postgres-api"}:
                    status = "build-failed" if build else "survived"
                    if not build:
                        command = (["tools/standalone-baseline/run.sh", "postgresql", f"--test-name-pattern={test}"]
                                   if kind == "postgres-api" else ["node", "--test", f"--test-name-pattern={test}",
                                    "tools/standalone-baseline/compound-mutations.test.mjs"])
                        code = run(command, f"{name}-test.log")
                        status = "killed" if code else "survived"
                elif build:
                    if "could not compile" in (Path(scratch) / f"{name}.log").read_text():
                        status = "build-failed"
                (ROOT / file).write_text(originals[file])
                results.append({"mutant": name, "result": status, "test": test})
                print(f"{name}: {status} ({test})", flush=True)
                if status == "build-failed":
                    print((Path(scratch) / f"{name}.log").read_text()[-2000:], flush=True)
        finally:
            for file, content in originals.items():
                (ROOT / file).write_text(content)
            if run(["cargo", "build", "--features", FEATURES], "restored-build.log"):
                raise RuntimeError("restored production build failed")
            (ROOT / "tools/standalone-baseline/compound-mutants.results.json").write_text(json.dumps(results, indent=2) + "\n")
    return int(any(r["result"] != "killed" for r in results))


if __name__ == "__main__":
    raise SystemExit(main())
