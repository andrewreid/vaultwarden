#!/usr/bin/env bash
# Run the FIL-02 checks against a real S3 server on this machine. See docs/ha/FIL-02-shared-storage.md.
#
# Usage: tools/fault-environment/real-store.sh
# Starts a pinned SeaweedFS, checks it on its own, runs the shared-storage suite on it and removes it again. That takes
# six minutes, because a link for a Send is followed until it expires. VW_CONTAINER_RUNTIME is `docker` (the default) or
# `container`, which is Apple's.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
image="docker.io/chrislusf/seaweedfs:4.60@sha256:0a796e4ce986c7ebe3993de8b356ef5c702fe113f18ce999b82f872170e98bae"
runtime="${VW_CONTAINER_RUNTIME:-docker}"
name="vw-fault-store-$$-${RANDOM}"

case "${runtime}" in
  docker)
    # The same daemon for the cleanup, even if the current context changes meanwhile
    DOCKER_CONTEXT="$(docker context show)"
    export DOCKER_CONTEXT
    ;;
  container) ;;
  *) echo "VW_CONTAINER_RUNTIME must be docker or container." >&2; exit 2 ;;
esac

port="$(node -p 'const s = require("net").createServer().listen(0, "127.0.0.1", () => { console.log(s.address().port); s.close(); }); ""' | head -n 1)"
trap '"${runtime}" rm --force "${name}" > /dev/null 2>&1 || echo "Could not remove the container ${name}" >&2' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
"${runtime}" run --detach --name "${name}" --cpus 2 --memory 1G --publish "127.0.0.1:${port}:8333" \
  --env AWS_ACCESS_KEY_ID=fixture-key --env AWS_SECRET_ACCESS_KEY=fixture-secret \
  "${image}" server -s3 -dir=/data -ip=127.0.0.1 -ip.bind=0.0.0.0 > /dev/null

export VW_FAULT_STORAGE=s3
export VW_FAULT_S3_UPSTREAM="s3://fixture-bucket?endpoint=http://127.0.0.1:${port}&region=us-west-2&access_key_id=fixture-key&secret_access_key=fixture-secret&enable_virtual_host_style=false"
node --input-type=module - "${here}/object-store.mjs" <<'JS'
const { ObjectStore } = await import(process.argv[2]);
const store = new ObjectStore(process.env.VW_FAULT_S3_UPSTREAM);
const deadline = Date.now() + 60_000;
for (;;) {
    const status = await store.request("PUT", "").then((answer) => answer.status, (error) => error.message);
    if (status === 200) break;
    if (Date.now() > deadline) throw new Error(`The S3 server is not ready: ${status}`);
    await new Promise((done) => setTimeout(done, 500));
}
JS

echo "Checking $("${runtime}" exec "${name}" weed version 2> /dev/null | sed -n 's/^version /SeaweedFS /p')"
ATTACHMENTS_FOLDER="${VW_FAULT_S3_UPSTREAM}" node "${here}/qualify-object-store.mjs"
if [[ "$(uname -s)" == Linux ]]; then
  "${here}/run.sh" shared-storage
else
  : "${VW_BASELINE_BIN:?Set it to a binary with the features postgresql and s3}"
  node "${here}/shared-storage.mjs"
fi
