#!/usr/bin/env bash
set -euo pipefail

# Автоматизация релиза bitbybeat:
# 1. Опционально бампает версию в Cargo.toml на основной ветке (master/main)
# 2. Переносит выбранный коммит в ветку release (fast-forward или cherry-pick)
# 3. Ставит аннотированный тег v<version> из Cargo.toml
# 4. При --push пушит в origin и опционально отслеживает сборку GitHub Actions (--watch)

usage() {
  cat <<'EOF'
Usage: scripts/release.sh [COMMIT] [OPTIONS]

Arguments:
  COMMIT              Commit/branch to release (default: current HEAD)

Options:
  --bump <level>      Bump Cargo.toml version before tagging: patch | minor | major | none (default: none)
  --push              Push master/release/tag to origin
  --watch             Wait for GitHub Actions release workflow (requires --push and gh)
  --dry-run           Print planned actions without modifying git state
  -h, --help          Show this help
EOF
}

COMMIT="HEAD"
BUMP="none"
DO_PUSH=false
DO_WATCH=false
DRY_RUN=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bump)
      BUMP="${2:-}"
      shift 2
      ;;
    --push)
      DO_PUSH=true
      shift
      ;;
    --watch)
      DO_WATCH=true
      shift
      ;;
    --dry-run)
      DRY_RUN=true
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
    *)
      COMMIT="$1"
      shift
      ;;
  esac
done

if [[ ! "$BUMP" =~ ^(none|patch|minor|major)$ ]]; then
  echo "Invalid --bump value: $BUMP (expected: none, patch, minor, major)" >&2
  exit 1
fi

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

if ! git diff --quiet || ! git diff --cached --quiet; then
  echo "Error: working tree has uncommitted changes. Commit or stash them first." >&2
  exit 1
fi

ORIG_BRANCH="$(git symbolic-ref --short HEAD 2>/dev/null || git rev-parse --short HEAD)"
TARGET_SHA="$(git rev-parse --verify "${COMMIT}^{commit}")"

MAIN_BRANCH="master"
if git show-ref --verify --quiet refs/heads/main; then
  MAIN_BRANCH="main"
fi

read_cargo_version() {
  grep -m1 '^version = ' Cargo.toml | sed -E 's/version = "(.*)"/\1/'
}

bump_semver() {
  local ver="$1"
  local level="$2"
  IFS='.' read -r maj min pat <<<"$ver"
  case "$level" in
    patch) pat=$((pat + 1)) ;;
    minor) min=$((min + 1)); pat=0 ;;
    major) maj=$((maj + 1)); min=0; pat=0 ;;
  esac
  echo "${maj}.${min}.${pat}"
}

CUR_VER="$(read_cargo_version)"
NEXT_VER="$CUR_VER"
if [[ "$BUMP" != "none" ]]; then
  NEXT_VER="$(bump_semver "$CUR_VER" "$BUMP")"
fi
TAG="v${NEXT_VER}"

if git rev-parse --verify --quiet "refs/tags/${TAG}" >/dev/null; then
  echo "Error: tag ${TAG} already exists!" >&2
  exit 1
fi

echo "==> Target commit : ${TARGET_SHA} ($(git log -1 --format='%s' "$TARGET_SHA"))"
echo "==> Version       : ${CUR_VER} -> ${NEXT_VER} (tag: ${TAG})"
echo "==> Push          : ${DO_PUSH} | Watch: ${DO_WATCH}"

if $DRY_RUN; then
  echo "[dry-run] No changes made."
  exit 0
fi

# 1. Bump version if requested (creates bump commit on current main branch, then targets it)
if [[ "$BUMP" != "none" ]]; then
  if [[ "$ORIG_BRANCH" != "$MAIN_BRANCH" ]]; then
    git checkout "$MAIN_BRANCH"
  fi
  if [[ "$TARGET_SHA" != "$(git rev-parse HEAD)" ]]; then
    echo "Error: --bump can only be used when releasing HEAD of ${MAIN_BRANCH}." >&2
    exit 1
  fi
  sed -i -E "0,/^version = \".*\"/s//version = \"${NEXT_VER}\"/" Cargo.toml
  cargo update -p bitbybeat --offline --quiet >/dev/null 2>&1 || cargo check --offline --quiet >/dev/null 2>&1 || true
  git add Cargo.toml
  if ! git diff --quiet Cargo.lock 2>/dev/null; then
    git add Cargo.lock
  fi
  git commit -m "chore(release): bump version to ${TAG}"
  TARGET_SHA="$(git rev-parse HEAD)"
fi

# Verify Cargo.toml at TARGET_SHA matches NEXT_VER
TARGET_CARGO_VER="$(git show "${TARGET_SHA}:Cargo.toml" | grep -m1 '^version = ' | sed -E 's/version = "(.*)"/\1/')"
if [[ "$TARGET_CARGO_VER" != "$NEXT_VER" ]]; then
  echo "Error: Cargo.toml at ${TARGET_SHA} has version ${TARGET_CARGO_VER}, expected ${NEXT_VER}." >&2
  exit 1
fi

# 2. Update release branch
if git show-ref --verify --quiet refs/heads/release; then
  git checkout release
  if git merge-base --is-ancestor HEAD "$TARGET_SHA"; then
    git merge --ff-only "$TARGET_SHA"
  else
    git cherry-pick "$TARGET_SHA"
  fi
else
  git checkout -b release "$TARGET_SHA"
fi

# 3. Create annotated tag
PREV_TAG="$(git describe --tags --abbrev=0 --match 'v*' HEAD^ 2>/dev/null || true)"
if [[ -n "$PREV_TAG" ]]; then
  NOTES="$(git log --oneline "${PREV_TAG}..HEAD")"
else
  NOTES="$(git log --oneline -n 10 HEAD)"
fi
git tag -a "$TAG" -m "Release ${TAG}" -m "$NOTES"

echo "==> Created tag ${TAG} on branch release ($(git rev-parse --short HEAD))"

# 4. Push & watch
if $DO_PUSH; then
  if [[ "$BUMP" != "none" ]]; then
    git push origin "$MAIN_BRANCH"
  fi
  git push origin release
  git push origin "$TAG"
  echo "==> Pushed release and ${TAG} to origin."

  if $DO_WATCH; then
    if command -v gh >/dev/null 2>&1; then
      echo "==> Waiting for GitHub Actions workflow 'release'..."
      sleep 3
      RUN_ID="$(gh run list --workflow=release.yml --limit=1 --json databaseId --jq '.[0].databaseId')"
      if [[ -n "$RUN_ID" ]]; then
        gh run watch "$RUN_ID" --exit-status
        echo "==> Release published:"
        gh release view "$TAG" --json url --jq '.url'
      fi
    else
      echo "gh CLI not found; skipping --watch." >&2
    fi
  fi
else
  echo "==> Dry local state ready. To publish, run:"
  echo "    git push origin release ${TAG}"
fi

# Return to original branch
git checkout "$ORIG_BRANCH" >/dev/null 2>&1 || true
