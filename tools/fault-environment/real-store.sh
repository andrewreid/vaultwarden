#!/usr/bin/env bash
# Run the FIL-02 checks against a real S3 server on this machine. See docs/ha/FIL-02-shared-storage.md.
#
# Usage: tools/fault-environment/real-store.sh
# Starts a pinned SeaweedFS, checks it on its own, runs the shared-storage suite on it and removes it again. That takes
# six minutes, because a link for a Send is followed until it expires.
#
# VW_CONTAINER_RUNTIME=apple|docker selects the runtime for SeaweedFS and PostgreSQL, as in run.sh.
# Images that were not there before are removed again. VW_KEEP_IMAGES=1 keeps them for the next run.
# The exit status is that of the checks, or 1 if only the cleanup failed.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
image="docker.io/chrislusf/seaweedfs:4.60@sha256:0a796e4ce986c7ebe3993de8b356ef5c702fe113f18ce999b82f872170e98bae"
runtime_module="${here}/../standalone-baseline/container-runtime.mjs"
VW_CONTAINER_RUNTIME="$(node --input-type=module -e '
  const { selectRuntime } = await import(process.argv[1]);
  try { console.log(selectRuntime()); } catch (error) { console.error(error.message); process.exitCode = 2; }
' "${runtime_module}")"
export VW_CONTAINER_RUNTIME
name="vw-fault-store-$$-${RANDOM}"

if [[ "${VW_CONTAINER_RUNTIME}" == docker ]]; then
  cli=docker
  # Keep the same daemon for both services and cleanup if the current context changes meanwhile.
  if [[ -z "${DOCKER_HOST:-}" ]]; then
    DOCKER_CONTEXT="${DOCKER_CONTEXT:-$(docker context show)}"
    export DOCKER_CONTEXT
  fi
  playwright="${here}/../../playwright"
  postgres="$(docker compose --project-directory "${playwright}" --file "${playwright}/docker-compose.yml" \
    --env-file "${playwright}/test.env" --profile playwright config --images Postgres)"
else
  cli=container
  postgres="$(node --input-type=module -e '
    const { appleService, databases } = await import(process.argv[1]);
    console.log(appleService(databases.postgresql).image);
  ' "${here}/../standalone-baseline/database-service.mjs")"
fi

has_image() { "${cli}" image inspect "$1" > /dev/null 2>&1; }
image_users() {
  if [[ "${cli}" == docker ]]; then
    docker ps --all --quiet --filter "ancestor=$1"
  else
    local reference
    reference="$(container image inspect "$1" | node -e '
      const images = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
      console.log(images[0].configuration.name);
    ')" || return
    container ls --all --format json | node -e '
      const containers = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
      for (const item of containers) {
        if (item.configuration.image.reference === process.argv[1]) console.log(item.id);
      }
    ' "${reference}"
  fi
}
absent=()
for ref in "${image}" "${postgres}"; do
  has_image "${ref}" || absent+=("${ref}")
done

child=""
run_errors=""
remove_store() {
  # Docker keeps the anonymous volume of the image otherwise
  if [[ "${cli}" == docker ]]; then docker rm --force --volumes "${name}"; else container rm --force "${name}"; fi > /dev/null
}
cleanup() {
  local status=$? failed="" ref users
  trap - EXIT
  trap '' INT TERM
  rm -f "${run_errors}"
  if "${cli}" inspect "${name}" > /dev/null 2>&1; then
    remove_store \
      || { echo "Could not remove the container ${name}" >&2; failed=1; }
  fi
  for ref in ${absent[@]+"${absent[@]}"}; do
    has_image "${ref}" || continue
    if [[ -n "${VW_KEEP_IMAGES:-}" ]]; then
      echo "Kept the image ${ref}, as VW_KEEP_IMAGES is set" >&2
    elif ! users="$(image_users "${ref}")"; then
      echo "Could not check which containers use ${ref}" >&2
      failed=1
    elif [[ -n "${users}" ]]; then
      echo "Kept the image ${ref}, as another container uses it by now" >&2
    elif "${cli}" image rm "${ref}" > /dev/null && ! has_image "${ref}"; then
      echo "Removed the image ${ref}, which was not there before" >&2
    else
      echo "Could not remove the image ${ref}" >&2
      failed=1
    fi
  done
  [[ "${status}" != 0 || -z "${failed}" ]] || status=1
  exit "${status}"
}
# Bash runs a trap only after the command in front of it has ended. So each command runs in the background, and a signal
# is passed on and waited for, as the command has a cleanup of its own.
interrupted() {
  trap '' INT TERM
  if [[ -n "${child}" ]]; then
    kill -TERM "${child}" 2> /dev/null || true
    wait "${child}" || true
  fi
  exit "$1"
}
run() {
  local status=0
  "$@" &
  child=$!
  wait "${child}" || status=$?
  child=""
  return "${status}"
}
trap cleanup EXIT
trap 'interrupted 130' INT
trap 'interrupted 143' TERM

# Nothing holds the port until the runtime publishes it, so another process can take it in between
run_errors="$(mktemp)"
for attempt in 1 2 3 4 5; do
  port="$(node -p 'const s = require("net").createServer().listen(0, "127.0.0.1", () => { console.log(s.address().port); s.close(); }); ""' | head -n 1)"
  status=0
  run "${cli}" run --detach --name "${name}" --cpus 2 --memory 1G --publish "127.0.0.1:${port}:8333" \
    --env AWS_ACCESS_KEY_ID=fixture-key --env AWS_SECRET_ACCESS_KEY=fixture-secret \
    "${image}" server -s3 -dir=/data -ip=127.0.0.1 -ip.bind=0.0.0.0 > /dev/null 2> "${run_errors}" || status=$?
  cat "${run_errors}" >&2
  [[ "${status}" != 0 ]] || break
  if [[ "${attempt}" == 5 ]] || ! grep -qiE "address already in use|port is already allocated" "${run_errors}"; then
    exit "${status}"
  fi
  remove_store 2> /dev/null || true
done

export VW_FAULT_STORAGE=s3
export VW_FAULT_S3_UPSTREAM="s3://fixture-bucket?endpoint=http://127.0.0.1:${port}&region=us-west-2&access_key_id=fixture-key&secret_access_key=fixture-secret&enable_virtual_host_style=false"
create_bucket="$(cat <<'JS'
const { ObjectStore } = await import(process.argv[1]);
const store = new ObjectStore(process.env.VW_FAULT_S3_UPSTREAM);
const deadline = Date.now() + 60_000;
for (;;) {
    const status = await store.request("PUT", "").then((answer) => answer.status, (error) => error.message);
    if (status === 200) break;
    if (Date.now() > deadline) throw new Error(`The S3 server is not ready: ${status}`);
    await new Promise((done) => setTimeout(done, 500));
}
JS
)"
run node --input-type=module --eval "${create_bucket}" "${here}/object-store.mjs"

echo "Checking $("${cli}" exec "${name}" weed version 2> /dev/null | sed -n 's/^version /SeaweedFS /p')"
ATTACHMENTS_FOLDER="${VW_FAULT_S3_UPSTREAM}" run node "${here}/qualify-object-store.mjs"
run "${here}/run.sh" shared-storage
