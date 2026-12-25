# Read once at the start of a provider's Bash or Zsh command. Nested scripts
# inherit the selected generation, including during a one-command repair.
case $- in *i*) return ;; esac
[ -n "${BASH_EXECUTION_STRING:-${ZSH_EXECUTION_STRING:-}}" ] || return
unset BASH_ENV ZDOTDIR
# Claude puts the command inside a quoted eval following its shell snapshot.
# Inspect only the start of that payload. Never evaluate the wrapper here.
_nc_command="${BASH_EXECUTION_STRING:-${ZSH_EXECUTION_STRING:-}}"
case "$_nc_command" in
    'source '*/shell-snapshots/snapshot-*" && eval '"*)
        _nc_command=${_nc_command#*" && eval '"} ;;
esac
case "$_nc_command" in
    '# nc-last'$'\n'*) _nc_mode=last ;;
    *) _nc_mode=current ;;
esac
unset _nc_command
# NC_CLEAR
_nc_done=
while IFS= read -r -d '' _nc_entry; do
    if [ -z "$_nc_entry" ]; then
        _nc_done=yes
        break
    fi
    export "$_nc_entry" || exit 125
done < <(NC_BRIDGE shell-refresh "$_nc_mode")
if [ -z "$_nc_done" ]; then
    printf '%s\n' 'nix3code: shell refresh failed. Command skipped. Fix the declaration with an editor or put # nc-last on its own first line for one repair command in the last successful shell. Retry normally afterward.' >&2
    exit 125
fi
unset _nc_done _nc_mode _nc_entry
