# Copyright 2026 Yerasuu
# Distributed under the terms of the GNU General Public License v3

EAPI=8

inherit unpacker

DESCRIPTION="Linux game launcher for GOG and other Windows games"
HOMEPAGE="https://github.com/yerasuu/decanter"

# The pacman package is a plain tarball of the release's build, glibc included.
RELEASE="https://github.com/yerasuu/decanter/releases/download/v${PV}"
SRC_URI="
	amd64? ( ${RELEASE}/decanter-${PV}-1-x86_64.pkg.tar.zst )
	arm64? ( ${RELEASE}/decanter-${PV}-1-aarch64.pkg.tar.zst )
"
S="${WORKDIR}"

LICENSE="GPL-3+"
SLOT="0"
KEYWORDS="-* ~amd64 ~arm64"
RESTRICT="mirror strip"
QA_PREBUILT="opt/decanter/*"

src_install() {
	dodir /opt
	cp -a opt/decanter "${ED}/opt/" || die
	dosym ../../opt/decanter/AppRun /usr/bin/decanter
	insinto /usr/share
	doins -r usr/share/applications usr/share/icons
}
