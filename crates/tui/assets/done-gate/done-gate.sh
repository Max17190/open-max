#!/bin/sh
# Open Max completion gate: run the check in the project root, exit 0 when it
# passes, and otherwise print its command, exit code and bounded head+tail
# output so both the first error and final summary fit inside the 500-char hook
# reason limit. The hook payload comes on stdin; drain it so the caller never
# sees EPIPE. An end that cannot be refused (blockable false) still needs an
# honest exit, since exit 0 there would record the end as verified.
check=${1:?usage: sh done-gate.sh '<check command>'}
cat > /dev/null
head=$(mktemp) || exit 1
tail=$(mktemp) || { rm -f "$head"; exit 1; }
trap 'rm -f "$head" "$tail"' EXIT
# Stream the first 496 bytes and the last 250 bytes so a verbose check costs
# bounded memory while preserving both the first error and the final summary;
# the check's exit code comes back on fd 3.
status=$( { { sh -c "$check" 2>&1 3>&-; echo $? >&3; } | { dd bs=1 count=496 > "$head" 2>/dev/null; tail -c 250 > "$tail"; }; } 3>&1 )
[ "$status" = 0 ] && exit 0
header=$(printf 'Not done: `%s` exits %s. Fix the cause, then end the turn again.' "$check" "$status")
printf '%s\n' "$header"
header_len=$(( $(printf '%s\n' "$header" | wc -c) ))
body_max=$(( 495 - header_len ))
[ "$body_max" -le 0 ] && exit 1
head_len=$(( $(wc -c < "$head") ))
if [ "$head_len" -le "$body_max" ]; then
    cat "$head"
elif [ "$body_max" -lt 25 ]; then
    dd bs=1 count="$body_max" < "$head" 2>/dev/null
else
    half=$(( (body_max - 5) / 2 ))
    tail_n=$(( body_max - 5 - half ))
    dd bs=1 count="$half" < "$head" 2>/dev/null
    printf '\n...\n'
    cat "$head" "$tail" | tail -c "$tail_n"
fi
exit 1
