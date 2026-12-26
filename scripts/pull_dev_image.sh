#!/usr/bin/env bash
# Tag the published development image as $1 when it matches this checkout.
#
# The image records the commit it was built from.  It is used only when every
# file the Dockerfile build reads is identical in that commit and in HEAD, so a
# changed, unpublished or half-published Dockerfile never runs in an old image.
# Otherwise this prints why, and the caller builds the image.  Under GitHub
# Actions the result is the step output `pulled`.
set -euo pipefail

TAG="${1:?usage: scripts/pull_dev_image.sh TAG}"
IMAGE="ghcr.io/mimiqdev/ruscv-sim-dev:main"
INPUTS=(Dockerfile .dockerignore scripts/debug/spike-5d996117-empty-progbuf.patch)

finish() {
    echo "$2"
    echo "pulled=$1" >> "${GITHUB_OUTPUT:-/dev/null}"
    exit 0
}

docker pull --quiet "${IMAGE}" || finish false "cannot pull ${IMAGE}; build it"
REVISION="$(docker image inspect --format \
    '{{ index .Config.Labels "org.opencontainers.image.revision" }}' "${IMAGE}")"
[[ "${REVISION}" =~ ^[0-9a-f]{40}$ ]] || finish false "${IMAGE} names no commit; build it"
git cat-file -e "${REVISION}^{commit}" 2>/dev/null \
    || git fetch --quiet --depth=1 origin "${REVISION}" \
    || finish false "cannot fetch ${REVISION}; build the image"
git diff --quiet "${REVISION}" HEAD -- "${INPUTS[@]}" \
    || finish false "image inputs changed since ${REVISION}; build the image"
docker tag "${IMAGE}" "${TAG}"
finish true "using ${IMAGE} from ${REVISION}"
