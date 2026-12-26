#!/bin/sh
set -eu
cd "$(dirname "$0")"
npm ci --ignore-scripts --no-audit --no-fund --registry=https://registry.npmjs.org
mkdir -p web/assets
./node_modules/.bin/esbuild src/react.jsx --bundle --minify --format=esm --target=esnext --jsx=automatic '--define:process.env.NODE_ENV="production"' --metafile=web/assets/react.meta.json --outfile=web/assets/react.js
./node_modules/.bin/esbuild src/vue.js --bundle --minify --format=esm --target=esnext --define:__VUE_OPTIONS_API__=true --define:__VUE_PROD_DEVTOOLS__=false --define:__VUE_PROD_HYDRATION_MISMATCH_DETAILS__=false --metafile=web/assets/vue.meta.json --outfile=web/assets/vue.js
sha256sum package-lock.json web/assets/*.js
