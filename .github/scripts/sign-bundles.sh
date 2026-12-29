#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Signs a release's update bundles with the owner's key (D-078), on a machine
# where nothing of Buildroot ran: the image builds sign theirs with a key they
# make and forget. Checks each as an image will, and that the image in it
# trusts this CA: else its machines could never be updated.
#
# Usage: CA=… CERT=… KEY=… sign-bundles.sh IN_DIR OUT_DIR
# CA, CERT and KEY are the contents of ca.pem, signing.pem and signing.key
# (docs/releasing.md). Needs rauc, unsquashfs and openssl.
set -euo pipefail
[ $# -eq 2 ] || { echo "usage: $0 IN_DIR OUT_DIR" >&2; exit 2; }
in=$1
out=$2

stop() {
	echo "::error::$*"
	exit 1
}

missing=()
[ -n "${CA:-}" ] || missing+=("the variable TERMOS_RAUC_CA")
[ -n "${CERT:-}" ] || missing+=("the secret TERMOS_RAUC_CERT")
[ -n "${KEY:-}" ] || missing+=("the secret TERMOS_RAUC_KEY")
if [ ${#missing[@]} -gt 0 ]; then
	list=$(printf ', %s' "${missing[@]}")
	stop "not set: ${list:2} (docs/releasing.md); then run the failed jobs again"
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
printf '%s\n' "$CA" >"$work/ca.pem"
printf '%s\n' "$CERT" >"$work/signing.pem"
(umask 077 && printf '%s\n' "$KEY" >"$work/signing.key")
# The programs below need the files, not these.
unset CA CERT KEY

# With a second one beside the owner's, images would also take its bundles.
[ "$(grep -c -- '-----BEGIN' "$work/ca.pem" || true)" = 1 ] ||
	stop "TERMOS_RAUC_CA must hold one certificate and nothing else"
openssl verify -no-CApath -no-CAstore -CAfile "$work/ca.pem" "$work/signing.pem" >/dev/null ||
	stop "TERMOS_RAUC_CERT was not signed by TERMOS_RAUC_CA, or is no longer valid"
public=$(openssl x509 -in "$work/signing.pem" -noout -pubkey)
[ "$public" = "$(openssl pkey -in "$work/signing.key" -pubout)" ] ||
	stop "TERMOS_RAUC_KEY is not the key of TERMOS_RAUC_CERT"

# The same check of the signature as in the images (post-build.sh).
cat >"$work/system.conf" <<EOF
[system]
compatible=termos-release
bootloader=noop
bundle-formats=-plain

[keyring]
path=$work/ca.pem
check-purpose=codesign
EOF

shopt -s nullglob
bundles=("$in"/*.raucb)
[ ${#bundles[@]} -gt 0 ] || stop "no update bundles in $in"
mkdir -p "$out"
for bundle in "${bundles[@]}"; do
	name=$(basename "$bundle")
	# --no-verify: the signature it has is nobody's. The content is checked
	# below, against the new one.
	rauc resign --no-verify --cert="$work/signing.pem" --key="$work/signing.key" "$bundle" "$out/$name"
	rauc --conf="$work/system.conf" extract "$out/$name" "$work/content"
	unsquashfs -cat "$work/content/rootfs.squashfs" etc/rauc/keyring.pem >"$work/trusted.pem"
	cmp -s "$work/trusted.pem" "$work/ca.pem" ||
		stop "the image in $name trusts another CA than TERMOS_RAUC_CA"
	rm -rf "$work/content" "$work/trusted.pem"
	echo "signed: $name"
done
