set -e
bundle=$1
dir=$2
shift 2
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/system" "$work/extra"
: > "$work/dropped"
split() {
  awk -v prefix="$2" '
    /-----BEGIN CERTIFICATE-----/ { n++; out = prefix n ".pem" }
    out { print > out }
    /-----END CERTIFICATE-----/ { close(out); out = "" }
  ' "$1"
}
concat() {
  [ -f "$1" ] || return 0
  cat "$@"
}
write_bundle() {
  mkdir -p "${bundle%/*}"
  { concat "$work"/system/*.pem; concat "$work"/extra/*.pem; } > "$bundle.tmp"
  chmod 644 "$bundle.tmp"
  mv -f "$bundle.tmp" "$bundle"
}
prefix() {
  echo "$work/extra/firebrick-$(basename "$1" .pem)-"
}
check() {
  from=$1
  shift
  [ -f "$1" ] || return 0
  printf '%s\n' "$@" > "$work/certs"
  openssl verify -check_ss_sig -no_check_time -auth_level 0 -CAfile "$from" "$@" \
    > "$work/verify" 2>&1 || :
  awk -v from="$from" -v dropped="$work/dropped" '
    FNR == NR { pending[$0] = 1; next }
    /^error 7 at 0 depth / { bad = 1; next }
    /^error [0-9]+ at [0-9]+ depth / { next }
    /^error .*: verification failed$/ {
      cert = $0
      sub(/^error /, "", cert)
      sub(/: verification failed$/, "", cert)
      if (bad && (cert in pending)) print cert >> dropped
      delete pending[cert]
      bad = 0
      next
    }
    /: OK$/ { cert = $0; sub(/: OK$/, "", cert); delete pending[cert]; bad = 0; next }
    error == "" && /[Ee]rror/ { error = $0 }
    other == "" { other = $0 }
    END {
      for (cert in pending) unchecked++
      if (!unchecked) exit
      reason = error != "" ? error : other != "" ? other : "openssl verify printed nothing"
      printf "unchecked %s: %s\n", from, reason
    }
  ' "$work/certs" "$work/verify"
}
system=
for candidate in ${FIREBRICK_SYSTEM_BUNDLES-/etc/ssl/certs/ca-certificates.crt \
  /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/ca-bundle.pem}; do
  [ -f "$candidate" ] || continue
  system=$candidate
  split "$system" "$work/system/"
  break
done
for file in "$@"; do
  [ -f "$file" ] || continue
  split "$file" "$(prefix "$file")"
done
write_bundle
command -v openssl >/dev/null 2>&1 || {
  echo "openssl is not installed, so $bundle holds every certificate unchecked and $dir has none of them" >&2
  exit 1
}
[ -z "$system" ] || check "$system" "$work"/system/*.pem
for file in "$@"; do
  [ -f "$file" ] || continue
  check "$file" "$(prefix "$file")"*.pem
done
while IFS= read -r cert; do
  [ -f "$cert" ] || continue
  subject=$(openssl x509 -in "$cert" -noout -subject)
  echo "dropped $subject"
  rm -f "$cert"
done < "$work/dropped"
write_bundle
[ -d "$dir" ] || { echo "$dir doesn't exist" >&2; exit 1; }
rm -f "$dir"/firebrick-*.pem
copy() {
  [ -f "$1" ] || return 0
  cp "$@" "$dir/"
}
copy "$work"/extra/*.pem
out=$(openssl rehash "$dir" 2>&1) || { echo "$out" >&2; exit 1; }
