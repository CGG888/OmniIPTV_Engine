#!/bin/sh
# Maintain the LinkEaseFull desktop entries owned by this LuCI package.
set -u

prefix="${IPKG_INSTROOT:-}"
manifest=/usr/share/omniiptv/omniiptv-plugin.json
standard=/usr/share/linkease/apps.d/20-omniiptv.json
legacy=/usr/share/linkeasefull/desktop-apps.d/20-omniiptv.json
action="${1:-}"

owned_link() {
	[ -L "$1" ] && [ "$(readlink "$1" 2>/dev/null)" = "$manifest" ]
}

case "$action" in
register)
	# The package owns the standard entry. Only the compatibility entry is
	# created here, and only when nothing else already occupies that path.
	[ -f "$prefix$manifest" ] || exit 1
	if [ ! -e "$prefix$legacy" ] && [ ! -L "$prefix$legacy" ]; then
		mkdir -p "${prefix}${legacy%/*}" || exit 1
		ln -s "$manifest" "$prefix$legacy" || exit 1
	fi
	;;
remove)
	# Never remove a replaced link or a user's file/directory.
	for entry in "$standard" "$legacy"; do
		if owned_link "$prefix$entry"; then
			rm -f "$prefix$entry" || exit 1
		fi
	done
	# The legacy directory is shared; only drop it if it is now empty.
	rmdir "$prefix/usr/share/linkeasefull/desktop-apps.d" 2>/dev/null || true
	;;
*)
	exit 2
	;;
esac
exit 0
