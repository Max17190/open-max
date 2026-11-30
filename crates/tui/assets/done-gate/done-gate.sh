# Run by done-gate.toml at each end of a turn, with the check as its argument.
# Exit 0 lets the end stand. Exit 1 refuses it, and what this prints (Open Max
# keeps the first 500 characters) goes back to the model as a user message.
check=${1:?usage: sh done-gate.sh '<check command>'}
# The turn_end payload on stdin is not needed. Always run the check: an end
# that cannot be refused (blockable false) still needs an honest exit, since
# exit 0 there would record the end as verified.
cat > /dev/null
head=$(mktemp) || exit 1
tail=$(mktemp) || { rm -f "$head"; exit 1; }
trap 'rm -f "$head" "$tail"' EXIT
# Stream the first 461 bytes and the last 220 bytes so a verbose check costs
# bounded memory while preserving both the first error and the final summary;
# the check's exit code comes back on fd 3.
status=$( { { sh -c "$check" 2>&1 3>&-; echo $? >&3; } | { dd bs=1 count=461 > "$head" 2>/dev/null; tail -c 220 > "$tail"; }; } 3>&1 )
[ "$status" = 0 ] && exit 0
printf 'Not done: `%s` exits %s. Fix the cause, then end the turn again.\n' "$check" "$status"
if [ "$(( $(wc -c < "$head") ))" -le 460 ]; then
    cat "$head"
else
    dd bs=1 count=220 < "$head" 2>/dev/null
    printf '\n...\n'
    cat "$head" "$tail" | tail -c 220
fi
exit 1
