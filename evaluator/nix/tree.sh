#!/usr/bin/env bash
# Our changes to Nix have two forms: `files` and `patches` beside this script, and a Git tree of Nix for the work on them.
#
# tree.sh make TREE [CLONE]    makes TREE, a clone of Nix with the changes. Its commit is Nix itself, so `git diff` shows all changes.
#   Nix comes from GitHub, or from CLONE, a repository that has the tag of this version.
# tree.sh save TREE            writes `files` and `patches` again from TREE: each clone of Nix with that tag, committed or not.
#   A new file goes into `files`. A change goes into the patch that has a line `diff --git` for this file. The text at the start of a patch stays.
#   It stops if `files` or `patches` got a change after the last `make` or `save` of TREE that it would delete. If TREE does not come from
#   here, it stops if they have a change that is in no commit.
#
# `eval_core.h` is in `crates/embed`. `save` only compares it, because the evaluator needs the same change.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
version=$(<"$here/version")
header=src/libexpr/eval-core/eval_core.h
our_header=$here/../crates/embed/eval_core.h

fail() {
  printf '%s\n' "$@" >&2
  exit 1
}

# The settings of a person must not change a patch.
in_tree() {
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_OPTIONAL_LOCKS=0 git -C "$tree" --literal-pathspecs \
    -c core.attributesFile=/dev/null -c core.excludesFile=/dev/null "$@"
}

# state FOLDER    the mode, the hash and the name of each file in FOLDER/files, and the lines of the changes in FOLDER/patches
state() {
  rm -f "$git_dir/index.ours"
  {
    GIT_INDEX_FILE=$git_dir/index.ours in_tree --work-tree="$1" add --force files &&
      GIT_INDEX_FILE=$git_dir/index.ours in_tree ls-files --stage &&
      awk 'FNR == 1 {changes = 0} /^diff --git / {changes = 1; next} changes' "$1"/patches/*.patch
  } | LC_ALL=C sort -u
}

make() {
  local from=https://github.com/NixOS/nix.git git_dir
  tree=$1
  [ ! -e "$tree" ] || fail "$tree exists"
  [ $# = 1 ] || from=$(cd "$2" && pwd)
  trap 'rm -rf "$tree"' EXIT
  git init --quiet "$tree"
  git -C "$tree" remote add origin "$from"
  git -C "$tree" fetch --quiet --depth 1 origin tag "$version"
  git -C "$tree" -c advice.detachedHead=false checkout --quiet "$version"
  cp -RPp "$here/files/." "$tree"
  cp "$our_header" "$tree/$header"
  # `--recount`: after a merge of two branches, the numbers in the lines `@@` are wrong.
  in_tree apply --recount --whitespace=nowarn "$here"/patches/*.patch
  in_tree add --intent-to-add --force .
  git_dir=$(in_tree rev-parse --absolute-git-dir)
  state "$here" >"$git_dir/ours"
  trap - EXIT
}

save() {
  local git_dir base conflicts status file patch no_patch=() deleted not_in_git
  tree=$(git -C "$1" rev-parse --show-toplevel)
  git_dir=$(in_tree rev-parse --absolute-git-dir)
  base=$(in_tree rev-parse --quiet --verify "refs/tags/$version^{commit}") || fail "$tree has no tag $version"
  conflicts=$(in_tree ls-files --unmerged)
  [ -z "$conflicts" ] || fail "$tree has conflicts:" "$conflicts"
  cmp "$our_header" "$tree/$header" || fail "Copy the right one of these two files over the other one."

  new=$(mktemp -d "$here/new.XXXXXX")
  trap 'rm -rf "$new"' EXIT
  mkdir "$new/files" "$new/patches" "$new/commit"
  for patch in "$here"/patches/*.patch; do
    sed '/^diff --git /,$d' "$patch" >"$new/patches/${patch##*/}"
    [ -s "$new/patches/${patch##*/}" ] || fail "$patch has no text about its reason at the start"
  done

  cp "$git_dir/index" "$new/index"
  export GIT_INDEX_FILE=$new/index
  in_tree add --all
  in_tree diff --cached --name-status --no-renames -z "$base" >"$new/changes"
  while IFS= read -r -d '' status && IFS= read -r -d '' file; do
    if [ "$file" = "$header" ]; then
      continue
    elif [ "$status" = A ]; then
      mkdir -p "$(dirname "$new/files/$file")"
      cp -Pp "$tree/$file" "$new/files/$file"
    elif patch=$(grep -rlxF "diff --git a/$file b/$file" "$here/patches"); then
      [[ $patch != *$'\n'* ]] || fail "$file is in more than one patch:" "$patch"
      # Without the line `index`, which is a conflict each time that two branches change a file.
      in_tree diff --cached --no-ext-diff --no-textconv --no-color --no-renames --text --unified=3 --diff-algorithm=myers \
        --src-prefix=a/ --dst-prefix=b/ "$base" -- "$file" | LC_ALL=C sed '/^index /d' >>"$new/patches/${patch##*/}"
    else
      no_patch+=("$file")
    fi
  done <"$new/changes"
  unset GIT_INDEX_FILE

  [ ${#no_patch[@]} = 0 ] || fail "These files of Nix are in no patch:" "${no_patch[@]/#/  }" \
    "Add a line for each of them to the end of its patch, and run this again:" \
    "  echo 'diff --git a/${no_patch[0]} b/${no_patch[0]}' >>$here/patches/NN-SUBJECT.patch" \
    "A new patch is a new file. It starts with a text: what it changes, and why Nix needs it."
  for patch in "$new"/patches/*.patch; do
    grep -q '^diff --git ' "$patch" || fail "${patch##*/} has no change any more. Delete it."
  done

  if [ -e "$git_dir/ours" ]; then
    cp "$git_dir/ours" "$new/before"
  else
    git -C "$here" archive HEAD files patches | tar -xf - -C "$new/commit"
    state "$new/commit" >"$new/before"
  fi
  state "$here" >"$new/now"
  state "$new" >"$new/after"
  deleted=$(LC_ALL=C sort -u "$new/before" "$new/after" | LC_ALL=C comm -23 "$new/now" -)
  [ -z "$deleted" ] || fail "This would delete changes in $here that are not in $tree:" "$deleted" \
    "Commit them. Then go to the commit from which $tree comes, run this there, and merge the two."

  rm -rf "$here/files" "$here/patches"
  mv "$new/files" "$new/patches" "$here"
  cp "$new/after" "$git_dir/ours"

  not_in_git=$(git -C "$here" ls-files --others files patches)
  [ -z "$not_in_git" ] || printf '%s\n' "\`nix build\` sees these new files after \`git add\`:" "$not_in_git"
}

case "${1:-} $#" in
"make 2" | "make 3" | "save 2") "$@" ;;
*) sed -n '2,/^set /{s/^# \{0,1\}//p;}' "$0" >&2; exit 2 ;;
esac
