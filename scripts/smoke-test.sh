#!/bin/sh
# Starts an image the way people do, without a network of its own, and checks
# that it answers, gives a link, and gives another one after a restart.
#   scripts/smoke-test.sh IMAGE
set -eu
image=$1
name=slim-email-smoke-$$

cleanup() {
    docker rm -f "$name" >/dev/null 2>&1 || true
    docker volume rm "$name-data" "$name-keys" >/dev/null 2>&1 || true
}
trap cleanup EXIT

wait_until_ready() {
    tries=0
    until docker exec "$name" slim-email-server healthcheck >/dev/null 2>&1; do
        tries=$((tries + 1))
        if [ "$tries" -ge 60 ]; then
            docker logs "$name" >&2
            echo "The server didn't start." >&2
            exit 1
        fi
        sleep 1
    done
}

check_link() {
    # A link is a secret, so only its shape is checked and nothing is printed.
    docker exec "$name" slim-email-server link --json | grep -q '"link": *"slimemail://' || {
        echo "No link after $1." >&2
        exit 1
    }
}

# As its own user, like install.sh and the server do.
for file in compose.yaml models/bge-small-en-v1.5/config.json models/bge-small-en-v1.5/model.safetensors; do
    docker run --rm --network none --entrypoint test "$image" -r "/usr/share/slim-email-server/$file" || {
        echo "The server can't read $file in the image." >&2
        exit 1
    }
done

docker run -d --name "$name" -e SLIM_EMAIL_PUBLIC_URL=https://127.0.0.1:8787 \
    --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges \
    --memory 384m -v "$name-data:/data" -v "$name-keys:/keys" "$image" >/dev/null
wait_until_ready
check_link "the first start"
docker restart "$name" >/dev/null
wait_until_ready
check_link "a restart"
echo "The image starts, answers and gives links."
