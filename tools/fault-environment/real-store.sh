#!/usr/bin/env bash
# Run the FIL-02 checks against a real S3 server on this machine. See docs/ha/FIL-02-shared-storage.md.
#
# Usage: tools/fault-environment/real-store.sh
# Starts a pinned SeaweedFS, checks it on its own, runs the shared-storage suite on it and removes it again. That takes
# six minutes, because a link for a Send is followed until it expires.
#
# VW_CONTAINER_RUNTIME is `docker` (the default) or `container`, which is Apple's. It only applies to SeaweedFS.
# Images that were not there before are removed again. VW_KEEP_IMAGES=1 keeps them for the next run.
# The exit status is that of the checks, or 1 if only the cleanup failed.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
image="docker.io/chrislusf/seaweedfs:4.60@sha256:0a796e4ce986c7ebe3993de8b356ef5c702fe113f18ce999b82f872170e98bae"
runtime="${VW_CONTAINER_RUNTIME:-docker}"
name="vw-fault-store-$$-${RANDOM}"

[[ "${runtime}" =~ ^(docker|container)$ ]] || { echo "VW_CONTAINER_RUNTIME must be docker or container." >&2; exit 2; }
# The same daemon for the cleanup, even if the current context changes meanwhile. The lab always needs Docker, for PostgreSQL.
DOCKER_CONTEXT="$(docker context show)"
export DOCKER_CONTEXT

playwright="${here}/../../playwright"
postgres="$(docker compose --project-directory "${playwright}" --file "${playwright}/docker-compose.yml" \
  --env-file "${playwright}/test.env" --profile playwright config --images Postgres)"

has_image() { "$1" image inspect "$2" > /dev/null 2>&1; }
absent=()
for entry in "${runtime} ${image}" "docker ${postgres}"; do
  has_image "${entry%% *}" "${entry#* }" || absent+=("${entry}")
done

child=""
cleanup() {
  local status=$? failed="" entry tool ref
  trap - EXIT
  trap '' INT TERM
  if "${runtime}" inspect "${name}" > /dev/null 2>&1; then
    # Docker keeps the anonymous volume of the image otherwise
    if [[ "${runtime}" == docker ]]; then docker rm --force --volumes "${name}"; else container rm --force "${name}"; fi > /dev/null \
      || { echo "Could not remove the container ${name}" >&2; failed=1; }
  fi
  for entry in ${absent[@]+"${absent[@]}"}; do
    tool="${entry%% *}" ref="${entry#* }"
    has_image "${tool}" "${ref}" || continue
    if [[ -n "${VW_KEEP_IMAGES:-}" ]]; then
      echo "Kept the image ${ref}, as VW_KEEP_IMAGES is set" >&2
    elif [[ "${tool}" == docker && -n "$(docker ps --all --quiet --filter "ancestor=${ref}")" ]]; then
      echo "Kept the image ${ref}, as another container uses it by now" >&2
    elif "${tool}" image rm "${ref}" > /dev/null && ! has_image "${tool}" "${ref}"; then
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

port="$(node -p 'const s = require("net").createServer().listen(0, "127.0.0.1", () => { console.log(s.address().port); s.close(); }); ""' | head -n 1)"
run "${runtime}" run --detach --name "${name}" --cpus 2 --memory 1G --publish "127.0.0.1:${port}:8333" \
  --env AWS_ACCESS_KEY_ID=fixture-key --env AWS_SECRET_ACCESS_KEY=fixture-secret \
  "${image}" server -s3 -dir=/data -ip=127.0.0.1 -ip.bind=0.0.0.0 > /dev/null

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

echo "Checking $("${runtime}" exec "${name}" weed version 2> /dev/null | sed -n 's/^version /SeaweedFS /p')"
ATTACHMENTS_FOLDER="${VW_FAULT_S3_UPSTREAM}" run node "${here}/qualify-object-store.mjs"
if [[ "$(uname -s)" == Linux ]]; then
  run "${here}/run.sh" shared-storage
else
  : "${VW_BASELINE_BIN:?Set it to a binary with the features postgresql and s3}"
  run node "${here}/shared-storage.mjs"
fi
