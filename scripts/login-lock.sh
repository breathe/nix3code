#!/usr/bin/env bash
# A named Provable lock can disappear with its coordinator. Keep a second
# lock in the actual test process, including during its EXIT trap.
mkdir -p "$HOME/.cache/nix3code"
# Never unlink this file. Every contender must lock the same inode.
exec 9>>"$HOME/.cache/nix3code/ios-logins.lock"
flock -n -E 75 9 || {
  status=$?
  if [[ $status == 75 ]]; then
    echo "Another guided login test is still running on this Mac." >&2
  fi
  exit "$status"
}
