#!/bin/sh
set -eu

[ "$(id -u)" != 0 ]
for tool in curl node npm deno bun; do
    if command -v "$tool" >/dev/null; then
        echo "Unexpected preinstalled $tool" >&2
        exit 1
    fi
done
cd "$HOME"
export JSLOOM_HOME="${JSLOOM_HOME:-$HOME/tool home}"
if [ "$1" = cold ]; then
    mkdir native web app
    jsl -C native init
    jsl -C web init bun &
    web=$!
    jsl -C app init deno &
    app=$!
    jsl -C native add rollup@4.52.4
    wait "$web"
    wait "$app"
    jsl -C app add is-odd@3.0.1
    jsl -C web add is-odd@3.0.1
    jsl -C native pin node@24.14.0
    jsl -C native sync --locked
    jsl -C app pin deno@2.9.9
    jsl -C app sync --locked
    jsl -C web sync
else
    jsl -C native sync --offline
    jsl -C app sync --offline
    jsl -C native env >/dev/null
    "$JSLOOM_HOME/shims/npm" --version
fi
[ "$(jsl -C native node -v)" = v24.14.0 ]
[ "$(jsl -C native node -p 'require("rollup").VERSION')" = 4.52.4 ]
[ "$(jsl -C app exec --no-sync deno eval 'import odd from "is-odd"; console.log(Deno.version.deno, odd(3))')" = '2.9.9 true' ]
[ "$(jsl -C web exec --no-sync bun -e 'console.log(require("is-odd")(3))')" = true ]
jsl doctor --all
