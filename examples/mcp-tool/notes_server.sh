# A tiny MCP server over stdio: newline-delimited JSON-RPC 2.0, in POSIX sh.
#
# It serves the markdown files of one directory, given as its argument,
# through two tools, so the example and its test need nothing but a POSIX
# shell and its standard tools. It reads the flat, one-line requests an MCP
# client sends and is not a general JSON parser: a value it cannot read is
# answered as missing. Replace it with any stdio MCP server you use.
LC_ALL=C
export LC_ALL
notes=${1:-.}

# The string field named $1 in the JSON on stdin, when it holds no quote and
# no backslash; nothing otherwise.
field() {
  sed -n 's/.*"'"$1"'":"\([^"\\]*\)".*/\1/p'
}

# Stdin as the body of a JSON string, every byte kept. od writes each byte
# in octal, and awk writes it back as a printf escape: a quote, a backslash or
# a control byte JSON-escaped, any other byte as itself.
quote() {
  printf "$(od -An -v -to1 | awk '
    BEGIN { name["010"] = "b"; name["011"] = "t"; name["012"] = "n"; name["014"] = "f"; name["015"] = "r" }
    {
      for (i = 1; i <= NF; i++) {
        byte = $i
        if (byte == "042" || byte == "134") printf "\\134\\%s", byte
        else if (byte in name) printf "\\134%s", name[byte]
        else if (byte < "040") printf "\\134u00%02x", substr(byte, 2, 1) * 8 + substr(byte, 3, 1)
        else printf "\\%s", byte
      }
    }')"
}

# The note names, one per line, sorted, with no newline after the last.
list() {
  [ ! -L "$notes" ] || return 0
  first=1
  for path in "$notes"/*.md; do
    [ ! -L "$path" ] && [ -f "$path" ] || continue
    [ "$first" = 1 ] || printf '\n'
    name=${path##*/}
    printf '%s' "${name%.md}"
    first=0
  done
}

# A tools/call result: $1 is isError, and the text comes from stdin.
result() {
  printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"' "$id"
  quote
  printf '"}],"isError":%s}}\n' "$1"
}

call() {
  # The arguments object first, then the rest, so a name inside the
  # arguments is never taken for the tool's.
  arguments=$(printf '%s\n' "$line" | sed -n 's/.*"arguments":{\([^{}]*\)}.*/\1/p')
  tool=$(printf '%s\n' "$line" | sed 's/"arguments":{[^{}]*}//' | field name)
  case $tool in
    list_notes) list | result false ;;
    read_note)
      name=$(printf '%s\n' "$arguments" | field name)
      path=$notes/$name.md
      case $name in
        '' | */* | . | ..) path= ;;
      esac
      if [ ! -L "$notes" ] && [ -n "$path" ] && [ ! -L "$path" ] && [ -f "$path" ]; then
        result false < "$path"
      else
        printf "no note named '%s'" "$name" | result true
      fi
      ;;
    *) printf "unknown tool '%s'" "$tool" | result true ;;
  esac
}

while IFS= read -r line || [ -n "$line" ]; do
  outer=$(printf '%s\n' "$line" | sed 's/"arguments":{[^{}]*}//')
  id=$(printf '%s\n' "$outer" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')
  # A message with no id is a notification, such as notifications/initialized.
  [ -n "$id" ] || continue
  method=$(printf '%s\n' "$outer" | field method)
  case $method in
    initialize)
      version=$(printf '%s\n' "$line" | field protocolVersion)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},' "$id" "${version:-2025-06-18}"
      printf '"serverInfo":{"name":"notes","version":"1.0.0"}}}\n'
      ;;
    tools/list)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[' "$id"
      printf '{"name":"list_notes","description":"List the notes by name","inputSchema":{"type":"object","properties":{}}},'
      printf '{"name":"read_note","description":"Read one note","inputSchema":{"type":"object","required":["name"],'
      printf '"properties":{"name":{"type":"string","description":"A name list_notes gave"}}}}]}}\n'
      ;;
    tools/call) call ;;
    ping) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"no method ' "$id"
      printf '%s' "$method" | quote
      printf '"}}\n'
      ;;
  esac
done
