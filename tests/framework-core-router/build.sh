#!/bin/sh
set -eu
cd "$(dirname "$0")"
npm ci --ignore-scripts --no-audit --no-fund --registry=https://registry.npmjs.org
mkdir -p web/assets
for app in react-core react-router vue-core vue-router; do
 case "$app" in react-*) ext=jsx;; *) ext=js;; esac
 ./node_modules/.bin/esbuild "src/$app.$ext" --bundle --minify --format=esm --target=esnext --jsx=automatic '--define:process.env.NODE_ENV="production"' --define:__VUE_OPTIONS_API__=true --define:__VUE_PROD_DEVTOOLS__=false --define:__VUE_PROD_HYDRATION_MISMATCH_DETAILS__=false --metafile="web/assets/$app.meta.json" --outfile="web/assets/$app.js"
done
sha256sum package-lock.json web/assets/*.js
