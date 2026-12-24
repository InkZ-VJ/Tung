#!/usr/bin/env bash
# Publishes the version in Cargo.toml: a GitHub release with Tung.zip for
# Apple silicon and Intel, then the matching cask in the Homebrew tap.
# Run on macOS from a pushed main, logged in with `gh auth login`.
# Running it again for the same version replaces the zip and the cask.
set -euo pipefail
cd "$(dirname "$0")/.."

repo=InkZ-VJ/Tung
tap=InkZ-VJ/homebrew-tap
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tag=v$version

if [[ -n $(git status --porcelain --untracked-files=no) ]]; then
  echo "Commit your changes first." >&2
  exit 1
fi
git fetch --quiet origin main
if [[ $(git rev-parse HEAD) != $(git rev-parse origin/main) ]]; then
  echo "Release from main as it is on GitHub: push or pull first." >&2
  exit 1
fi

UNIVERSAL=1 INSTALL=0 scripts/bundle-macos.sh
sha=$(shasum -a 256 dist/Tung.zip | cut -d' ' -f1)

if gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then
  gh release upload "$tag" dist/Tung.zip --repo "$repo" --clobber
else
  gh release create "$tag" dist/Tung.zip --repo "$repo" --target "$(git rev-parse HEAD)" \
    --title "Tung $version" --generate-notes
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gh repo clone "$tap" "$work" -- --quiet
mkdir -p "$work/Casks"
cat > "$work/Casks/tung.rb" <<RUBY
cask "tung" do
  version "$version"
  sha256 "$sha"

  url "https://github.com/$repo/releases/download/v#{version}/Tung.zip"
  name "Tung"
  desc "Browse Google Cloud Storage and S3 buckets"
  homepage "https://github.com/$repo"

  depends_on macos: ">= :big_sur"

  app "Tung.app"

  zap trash: "~/Library/Application Support/bucket-gui"
end
RUBY
git -C "$work" add Casks/tung.rb
if git -C "$work" diff --cached --quiet; then
  echo "The cask is already at $version."
else
  git -C "$work" -c user.name="$(git config user.name)" -c user.email="$(git config user.email)" \
    commit --quiet -m "tung $version"
  git -C "$work" push --quiet origin HEAD:main
fi
echo "Released $tag. Install it with: brew install --cask inkz-vj/tap/tung"
