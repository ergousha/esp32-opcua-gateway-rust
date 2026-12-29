#!/usr/bin/env bash
# Builds the gateway web SPA (web/) and uploads it to its private S3 bucket.
#
#   scripts/web-deploy.sh
#
# Run after `terraform apply` in cloud/ (which writes config.json into the
# bucket) and after any change under web/. Hashed assets are cached for a year
# at CloudFront; index.html is cached for a minute so no CloudFront
# invalidation is needed. Requires owner AWS credentials, npm, and terraform.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
bucket="${WEB_BUCKET:-$(terraform -chdir="$root/cloud" output -raw web_bucket_name)}"
url="$(terraform -chdir="$root/cloud" output -raw web_url 2>/dev/null || true)"

cd "$root/web"
npm ci --ignore-scripts
npm run typecheck
npm run lint
npm test
npm run build

# Refuse anything that looks like a secret in the built bundle.
if grep -rIl -e 'PRIVATE KEY' -e 'aws_secret_access_key' -e 'AKIA[0-9A-Z]\{16\}' dist; then
  echo "refusing: the build contains something that looks like a secret" >&2
  exit 1
fi

# The CloudFront CSP is script-src 'self'; style-src 'self'.
if grep -nE '<script>|<script [^>]*>[^<]|<style|style=' dist/index.html; then
  echo "refusing: dist/index.html contains inline script or style blocked by CSP" >&2
  exit 1
fi

# Assets first, so a new index.html never points at a missing file.
aws s3 sync dist/assets "s3://$bucket/assets" --cache-control "public, max-age=31536000, immutable"
aws s3 cp dist/index.html "s3://$bucket/index.html" --cache-control "max-age=60" --content-type "text/html; charset=utf-8"
aws s3 sync dist "s3://$bucket" --delete --exclude config.json --exclude index.html --exclude 'assets/*' \
  --cache-control "max-age=60"
echo "deployed to s3://$bucket ${url:+($url)}"
