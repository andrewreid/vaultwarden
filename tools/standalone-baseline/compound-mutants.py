#!/usr/bin/env python3
"""Apply one compound-mutation mutant, build it, run the killing test and restore exact source bytes.

Run only in an idle checkout. The PostgreSQL mutant uses the isolated baseline database.
No forge or extra worktree is used.
The final build is restored to production source even when a mutant fails to compile.
"""
import json
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
FEATURES = os.environ.get("VW_COMPOUND_MUTANT_FEATURES", "sqlite,mysql,postgresql,enable_mimalloc,s3,unsafe_test_mode")
CIPHERS = "src/api/core/ciphers.rs"
SEND = "src/db/models/send.rs"
MODEL = "src/db/models/cipher.rs"
COLLECTION = "src/db/models/collection.rs"
GROUP = "src/db/models/group.rs"
DB = "src/db/mod.rs"
ORG = "src/api/core/organizations.rs"
GRANT_RACE = "DB-08 grant replacement fences"
PURGE_RACE = "DB-08 purge keeps post-selection"
MYSQL_EDIT = "DB-08 InnoDB disjoint member edits"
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
    ("absent-direct-grant-unfenced", DB,
     'ORDER BY "users_organizations"."uuid" FOR NO KEY UPDATE',
     'ORDER BY "users_organizations"."uuid" FOR KEY SHARE',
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

    ("editor-membership-fence", MODEL, "ORDER BY uuid FOR NO KEY UPDATE)", "ORDER BY uuid FOR KEY SHARE)",
     "postgres-api", "DB-06 held writes fence"),
    ("admin-membership-fence", DB, "memberships.for_no_key_update().load::<MembershipId>(connection)?;", "memberships.for_key_share().load::<MembershipId>(connection)?;",
     "postgres-api", "DB-06 held writes fence"),
    ("membership-insertion-parent-gate", "src/db/mod.rs", ".for_no_key_update().load::<OrganizationId>(connection)?", ".for_key_share().load::<OrganizationId>(connection)?",
     "postgres-api", "DB-06 a new administrative membership waits"),
    ("destination-authority-fence", CIPHERS, "RevisionScope::organization_actor(org, &headers.user.uuid)", "{ let _ = org; RevisionScope::user(&headers.user.uuid) }",
     "postgres-api", "DB-06 destination collection authority"),
    ("org-purge-authority-fence", "src/db/mod.rs", ".for_no_key_update().load::<MembershipId>(connection)?;", ".for_key_share().load::<MembershipId>(connection)?;",
     "postgres-api", "DB-06 organization purge keeps"),
    ("folder-assignment-fence", "src/db/models/folder.rs", ".for_share().first::<Self>(conn).optional()", ".first::<Self>(conn).optional()",
     "postgres-api", "DB-06 folder references"),
    ("bulk-collection-permission", "src/api/core/organizations.rs", ".is_some_and(|(read_only, hide_passwords, _manage)| !read_only && !hide_passwords)",
     ".is_some_and(|(_read_only, _hide_passwords, _manage)| true)", "postgres-api", "bulk collection routes"),
    ("bulk-collection-order", "src/api/core/organizations.rs", "cipher_ids.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));", "cipher_ids.sort_by(|a, b| b.as_ref().cmp(a.as_ref()));",
     "postgres-api", "DB-06 bulk share move"),
    ("bulk-share-order", CIPHERS, "ids.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));", "let _ = &ids;",
     "postgres-api", "DB-06 bulk share move"),
    ("bulk-share-ownership", CIPHERS, "locked.into_iter().filter(|c| c.is_owned_by_user(&headers.user.uuid)).collect()", "locked.into_iter().collect()",
     "api", "DB-06 bulk share requires"),
    ("attachment-reservation-reload", CIPHERS, "if let Some(old) = &attachment {", "if let Some(old) = attachment.as_ref().filter(|_| false) {",
     "postgres-api", "DB-06 upload reloads"),
    ("partial-access-check", CIPHERS, "if !cipher.is_accessible_to_user(&headers.user.uuid, CipherAccessScope::User, &conn).await {",
     "if false {", "api", "DB-06 partial updates and attachment deletion"),
    ("attachment-delete-access-check", CIPHERS, "if !cipher.is_deletable_by_user(&headers.user.uuid, scope, conn).await {",
     "if false {", "api", "DB-06 partial updates and attachment deletion"),
    ("save-confirmed-membership", CIPHERS, ".filter(|m| m.status == MembershipStatus::Confirmed as i32)", ".filter(|m| m.status == MembershipStatus::Confirmed as i32 || true)", "postgres-api", "DB-06 waiting saves and empty-item imports"),
    ("import-confirmed-membership", "src/api/core/organizations.rs", ".filter(|m| m.status == MembershipStatus::Confirmed as i32)", "", "postgres-api", "DB-06 waiting saves and empty-item imports"),
    ("personal-purge-byte-cleanup", CIPHERS, "let cleanup = Cipher::delete_attachment_files(attachments).await;", "drop(attachments); let cleanup: EmptyResult = Ok(());",
     "api", "DB-06 personal purge removes"),
    ("mysql-bulk-org-recipient-prelock", "src/db/mod.rs", ".filter(users_organizations::org_uuid.eq_any(orgs))", ".filter(users_organizations::org_uuid.eq_any(Vec::<OrganizationId>::new()))",
     "mysql-api", "DB-06 partial updates and attachment deletion"),


    ("trash-purge-deadline-recheck", MODEL, "if current.deleted_at.is_none_or(|deleted| deleted >= dt) {", "if false {",
     "postgres-api", "DB-06 scheduled purges recheck"),
    ("send-purge-deadline-recheck", SEND, "if current.deletion_date >= cutoff {", "if { let _ = cutoff; false } {",
     "postgres-api", "DB-06 scheduled purges recheck"),
    ("bulk-cleanup-continues", CIPHERS,
     "cleanup_error.get_or_insert(error);", "cleanup_error.get_or_insert(error); return Err(cleanup_error.take().unwrap());", "s3-api", "DB-06 bulk byte cleanup"),
    ("send-cleanup-emits-delete", "src/api/core/sends.rs", "let cleanup = send.delete_file().await;",
     "send.delete_file().await?; let cleanup: EmptyResult = Ok(());", "s3-api", "DB-06 bulk byte cleanup"),


    ("bulk-access-intermediate-commit", "src/api/core/organizations.rs",
     "changed.push(collection.uuid);",
     "conn.run(|c| diesel::connection::SimpleConnection::batch_execute(c, \"COMMIT; BEGIN\")).await.map_err(Error::from)?; changed.push(collection.uuid);",
     "api", "DB-06 bulk collection access updates"),

    ("db08-bulk-writes-collection", ORG, "collection.update_users_revision(&conn).await?;",
     "collection.save(&conn).await?;", "postgres-api", "DB-08 bulk access leaves collection keys untouched"),
    ("db08-collection-key-upsert", ORG, "collection.update_metadata(&conn).await?;",
     "if true { collection.save(&conn).await?; } else { collection.update_metadata(&conn).await?; }", "postgres-api", GRANT_RACE),
    ("db08-widen-grants", DB, "user_uuid = $2 OR uuid = ANY($3)",
     "user_uuid = $2 OR uuid = ANY($3) OR org_uuid = $1", "postgres-api", GRANT_RACE),
    ("db08-miss-old-group", DB, "gu.groups_uuid = $4 OR gu.groups_uuid = ANY($5)",
     "gu.groups_uuid = ANY($5)", "postgres-api", "DB-08 group replacement plans"),
    ("db08-miss-old-direct", DB, "WHERE uc.collection_uuid IN (SELECT id FROM touched)",
     "WHERE false AND uc.collection_uuid IN (SELECT id FROM touched)", "postgres-api", "DB-06 held writes fence"),
    ("db08-miss-wide-writer", DB, "access_all OR atype = ANY($9)",
     "atype = ANY($9)", "postgres-api", "DB-08 bulk access waits for a grantless"),
    ("db08-purge-lock-all", MODEL, "RevisionScope::OrganizationPurge(org_uuid.clone(), actor.clone())",
     "if true { RevisionScope::organization(org_uuid, std::slice::from_ref(actor)) } else { RevisionScope::OrganizationPurge(org_uuid.clone(), actor.clone()) }", "postgres-api", PURGE_RACE),
    ("db08-purge-relock-parents", MODEL, "cipher.delete_locked_rows(conn).await?",
     "cipher.delete_rows(conn).await?.1", "postgres-api", PURGE_RACE),
    ("db08-purge-global-revision", MODEL,
     "snapshot.map_or(!my_items.is_empty(), |ids: &[CipherId]| !ids.is_empty())",
     "!my_items.is_empty()", "postgres-api", "DB-08 purge does not revise"),
    ("db08-purge-global-cleanup", MODEL, "delete_shared_by_organization(org_uuid, snapshot, conn)",
     "delete_shared_by_organization(org_uuid, None, conn)", "postgres-api", PURGE_RACE),
    ("db08-purge-no-cipher-fence", MODEL, ".order(ciphers::uuid).for_update().load::<Self>(conn)",
     ".order(ciphers::uuid).load::<Self>(conn)", "postgres-api", PURGE_RACE),
    ("db08-drop-direct-revision", COLLECTION, "User::try_update_uuid_revisions(&users, conn).await?;",
     "drop(users);", "postgres-api", "DB-08 bulk access waits for a grantless"),
    ("db08-first-direct-wins", COLLECTION, "                .rev()\n                .filter(|grant|",
     "                .filter(|grant|", "postgres-api", GRANT_RACE),
    ("db08-first-group-grant-wins", GROUP, "                .rev()\n                .filter(|grant|",
     "                .filter(|grant|", "postgres-api", GRANT_RACE),
    ("db08-skip-access-all-fallback", DB,
     "OR $7 OR EXISTS (SELECT 1 FROM groups WHERE uuid = $4 AND organizations_uuid = $1 AND access_all)",
     "OR ($7 AND false)", "postgres-api", "DB-08 access-all group changes"),
    ("db08-widen-mysql-member-edit", DB, "RevisionScope::MemberEdit(_, users) => return Ok(users.to_vec()),",
     "RevisionScope::MemberEdit(org, users) => (Some(org.clone()), users.to_vec()),", "mysql-api", MYSQL_EDIT),
    ("db08-mysql-index-scan", DB, "if member_edit {",
     "if member_edit && users.len() == 1 {", "mysql-api", MYSQL_EDIT),
]


def main():
    env = dict(os.environ, CARGO_PROFILE_DEV_DEBUG="0", CARGO_BUILD_JOBS="4")
    target = Path(env.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    env["VW_BASELINE_BIN"] = str(target / "debug/vaultwarden")
    originals = {name: (ROOT / name).read_text() for name in {m[1] for m in MUTANTS}}
    chosen = set(sys.argv[1:])
    report = Path(env.get("VW_COMPOUND_MUTANT_REPORT", ROOT / "tools/standalone-baseline/compound-mutants.results.json"))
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
                segment = {
                    "edit-trashed-item": "async fn put_cipher_impl(",
                    "partial-access-check": "async fn put_cipher_partial(",
                    "attachment-delete-access-check": "async fn delete_cipher_attachment_by_id(",
                    "import-confirmed-membership": "async fn post_org_import(",
                    "personal-purge-byte-cleanup": "async fn purge_personal_vault(",
                    "send-cleanup-emits-delete": "async fn delete_send(",
                    "bulk-access-intermediate-commit": "async fn post_bulk_access_collections(",
                    "bulk-collection-permission": "async fn post_bulk_collections(",
                    "org-purge-authority-fence": "                    RevisionScope::OrganizationPurge(_, actor) => {",
                    "destination-authority-fence": "async fn share_cipher_by_uuid(",
                    "db08-bulk-writes-collection": "async fn post_bulk_access_collections(",
                    "db08-drop-direct-revision": "async fn save_under_grant_fence(",
                }.get(name)
                if segment:
                    start = source.index(segment)
                    if old not in source[start:]:
                        raise RuntimeError(f"{name}: segment anchor changed")
                    source = source[:start] + source[start:].replace(old, new, 1)
                else:
                    source = source.replace(old, new, 1)
                (ROOT / file).write_text(source)
                build = run(["cargo", "test" if kind == "unit" else "build", "--features", FEATURES,
                             *(["--bin", "vaultwarden", test] if kind == "unit" else [])], f"{name}.log")
                binary_sha256 = None
                code = build
                status = "killed" if kind == "unit" and code else "survived"
                if kind in {"api", "postgres-api", "mysql-api", "s3-api"}:
                    status = "build-failed" if build else "survived"
                    if not build:
                        import shutil
                        binary = Path(scratch) / f"vaultwarden-{name}"
                        shutil.copy2(target / "debug/vaultwarden", binary)
                        binary.chmod(0o555)
                        binary_sha256 = hashlib.sha256(binary.read_bytes()).hexdigest()
                        env["VW_BASELINE_BIN"] = str(binary)
                        env.pop("VW_BASELINE_FILE_STORAGE", None)
                        if kind == "s3-api":
                            env["VW_BASELINE_FILE_STORAGE"] = "s3"
                        command = (["tools/standalone-baseline/run.sh", "mysql" if kind == "mysql-api" else "postgresql", f"--test-name-pattern={test}"]
                                   if kind in {"postgres-api", "mysql-api"} else ["node", "--test", f"--test-name-pattern={test}",
                                    "tools/standalone-baseline/file-operations.test.mjs" if kind == "s3-api" else "tools/standalone-baseline/compound-mutations.test.mjs"])
                        code = run(command, f"{name}-test.log")
                        status = "killed" if code else "survived"
                elif build:
                    if "could not compile" in (Path(scratch) / f"{name}.log").read_text():
                        status = "build-failed"
                (ROOT / file).write_text(originals[file])
                redundant = {
                    "save-confirmed-membership": "Current API paths also require confirmed status in can_edit_any_collection, has_custom_permission, write accessibility, or the enclosing collection-bearing coordinator under the same membership fence.",
                }.get(name) if status == "survived" else None
                log = Path(scratch) / (f"{name}-test.log" if kind != "unit" and not build else f"{name}.log")
                failure = log.read_text()[-3500:] if status == "killed" else ""
                results.append({"mutant": name, "result": status, "test": test,
                                **({"binary_sha256": binary_sha256} if binary_sha256 else {}),
                                **({"failure": failure} if failure else {}),
                                **({"assessment": redundant} if redundant else {})})
                report.write_text(json.dumps(results, indent=2) + "\n")
                print(f"{name}: {status} ({test})", flush=True)
                if status == "survived":
                    print(log.read_text()[-1200:], flush=True)
                if status == "build-failed":
                    print((Path(scratch) / f"{name}.log").read_text()[-2000:], flush=True)
        finally:
            for file, content in originals.items():
                (ROOT / file).write_text(content)
            if run(["cargo", "build", "--features", FEATURES], "restored-build.log"):
                raise RuntimeError("restored production build failed")
            report.write_text(json.dumps(results, indent=2) + "\n")
    return int(any(r["result"] != "killed" and not r.get("assessment") for r in results))


if __name__ == "__main__":
    raise SystemExit(main())
