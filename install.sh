#!/bin/sh
# Installs or updates the server on a Linux machine with Docker, then shows the
# link and QR code that the app opens. This file is all you need.
# Docker would read the rest of a piped script, hence every </dev/null.
#   sh install.sh [folder]        default: ~/slim-email-server
# SLIM_EMAIL_VERSION=1.2.3 installs that version instead of the newest.
set -eu
folder=${1:-$HOME/slim-email-server}
version=${SLIM_EMAIL_VERSION:-latest}
image=ghcr.io/deanopen/slim-email-server:$version

fail() {
    echo "$1" >&2
    exit 1
}

[ "$(uname -s)" = Linux ] || fail "This is for a Linux machine. For a Mac or Windows PC, see https://github.com/DeanOpen/slim-email-server/blob/master/docs/setup.md"
docker compose version >/dev/null 2>&1 || fail "Install Docker with its compose plugin first: https://docs.docker.com/engine/install/"
docker info >/dev/null 2>&1 || fail "Docker doesn't answer. Start it, or run this as a user who may use it."

docker pull "$image" || docker image inspect "$image" >/dev/null 2>&1 || fail "Couldn't download $image."
mkdir -p "$folder"
cd "$folder"
# A file that is there may have been changed on purpose.
# An empty one is left from a try that failed.
if [ ! -s compose.yaml ]; then
    docker run --rm --network none --entrypoint cat "$image" /usr/share/slim-email-server/compose.yaml </dev/null >compose.yaml.new
    mv compose.yaml.new compose.yaml
fi
if [ "$version" != latest ]; then
    touch .env
    grep -v '^SLIM_EMAIL_VERSION=' .env >.env.new || true
    echo "SLIM_EMAIL_VERSION=$version" >>.env.new
    mv .env.new .env
fi
docker compose up -d

tries=0
until docker compose exec -T slim-email slim-email-server healthcheck </dev/null >/dev/null 2>&1; do
    tries=$((tries + 1))
    [ "$tries" -lt 60 ] || fail "The server didn't start. See: cd $folder && docker compose logs"
    sleep 1
done
echo "The server runs. Its settings are in $folder."
docker compose exec -T slim-email slim-email-server link </dev/null
