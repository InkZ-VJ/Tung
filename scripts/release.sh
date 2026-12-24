#!/usr/bin/env bash
# Publishes the version in Cargo.toml: a GitHub release with Tung.zip for
# Apple silicon and Intel, then the matching cask in the Homebrew tap.
# Run on macOS from a pushed main, logged in with `gh auth login`.
# Running it again for a released version keeps its zip, so downloads keep
# matching their checksum, and only rewrites the cask.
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

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then
  echo "$tag is already released, so its Tung.zip is kept."
  gh release download "$tag" --repo "$repo" --pattern Tung.zip --dir "$work"
  zip=$work/Tung.zip
else
  UNIVERSAL=1 INSTALL=0 scripts/bundle-macos.sh
  zip=dist/Tung.zip
  gh release create "$tag" "$zip" --repo "$repo" --target "$(git rev-parse HEAD)" \
    --title "Tung $version" --generate-notes
fi
sha=$(shasum -a 256 "$zip" | cut -d' ' -f1)

gh repo clone "$tap" "$work/tap" -- --quiet
mkdir -p "$work/tap/Casks"
cat > "$work/tap/Casks/tung.rb" <<RUBY
cask "tung" do
  version "$version"
  sha256 "$sha"

  url "https://github.com/$repo/releases/download/v#{version}/Tung.zip"
  name "Tung"
  desc "Browse Google Cloud Storage and S3 buckets"
  homepage "https://github.com/$repo"

  depends_on :macos

  app "Tung.app"

  postflight_steps do
    run "/usr/bin/xattr", args: ["-dr", "com.apple.quarantine", "{{appdir}}/Tung.app"],
                          writable_paths: ["Tung.app"], writable_base: :appdir
  end

  zap trash: "~/Library/Application Support/bucket-gui"
end
RUBY
git -C "$work/tap" add Casks/tung.rb
if git -C "$work/tap" diff --cached --quiet; then
  echo "The cask is already at $version."
else
  git -C "$work/tap" -c user.name="$(git config user.name)" -c user.email="$(git config user.email)" \
    commit --quiet -m "tung $version"
  git -C "$work/tap" push --quiet origin HEAD:main
fi
echo "Released $tag. Install it with: brew install --cask inkz-vj/tap/tung"
