#!/bin/sh
# Changes to the code that `make open-api` generates in the folder $1.
set -eu

# The generator template pins reqwest ^0.12; the client uses 0.13 and the types must match.
perl -pi -e 's/^reqwest = \{ version = "\^0\.12"/reqwest = { version = "^0.13"/' "$1/Cargo.toml"
grep -q 'reqwest = { version = "^0.13"' "$1/Cargo.toml" || {
  echo "$1/Cargo.toml: reqwest patch failed"
  exit 1
}

# A satellite source newer than the client must not fail the whole list it is in.
for name in client_type image_collection; do
  file="$1/src/models/$name.rs"
  grep -q 'serde(other)' "$file" || perl -0pi -e '
    s/(pub enum \w+ \{.*?,)\s*\n\}/$1\n    \/\/\/ One the server has and this client does not know.\n    #[serde(other)]\n    Unknown,\n}/s;
    s/(match self \{.*?\n)(        \})/$1            Self::Unknown => write!(f, "Unknown"),\n$2/s;
  ' "$file"
  [ "$(grep -c 'Unknown' "$file")" = 2 ] || {
    echo "$file: patch for unknown values failed"
    exit 1
  }
done
