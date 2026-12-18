#!/bin/sh
# Hands the data and cache volumes to the unprivileged user, then runs the server as that user.
# The JS image ran as root, so volumes it created (and their files) belong to root; they are
# chowned once — later starts find nothing to change and skip it.
set -eu
APP_UID=10001
APP_GID=10001
if [ "$(id -u)" = 0 ]; then
    for dir in "${DATA_DIR:-/app/data}" "${CACHE_DIR:-/app/cache}"; do
        mkdir -p "$dir"
        if [ -n "$(find "$dir" \( ! -user "$APP_UID" -o ! -group "$APP_GID" \) -print -quit)" ]; then
            echo "Handing $dir to uid $APP_UID"
            chown -R "$APP_UID:$APP_GID" "$dir"
        fi
    done
    exec setpriv --reuid="$APP_UID" --regid="$APP_GID" --init-groups -- "$@"
fi
# Started with --user: run as that user
exec "$@"
