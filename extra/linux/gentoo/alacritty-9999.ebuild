# Copyright 2017-2026 Gentoo Authors
# Distributed under the terms of the GNU General Public License v2

EAPI=8

RUST_MIN_VER="1.85.0"
inherit cargo desktop git-r3 shell-completion

DESCRIPTION="GPU-accelerated terminal emulator with native Plasma tabs and overlay scrolling"
HOMEPAGE="https://github.com/HueponiK/alacritty"
EGIT_REPO_URI="${HOMEPAGE}.git"
EGIT_BRANCH="master"

LICENSE="Apache-2.0 BSD BSD-2 Boost-1.0 CC0-1.0 ISC MIT MPL-2.0 Unicode-3.0"
SLOT="0"
IUSE="wayland +X"
REQUIRED_USE="|| ( wayland X )"

DEPEND="
	dev-qt/qtbase:6[gui,widgets]
	media-libs/fontconfig:=
	media-libs/freetype:2
	x11-libs/libxkbcommon[X?,wayland?]
	X? ( x11-libs/libxcb:= )
"
RDEPEND="${DEPEND}
	kde-plasma/breeze:6
	kde-plasma/plasma-integration:6
	media-libs/mesa[X?,wayland?]
	sys-libs/ncurses:0
	virtual/zlib:=
	wayland? ( dev-libs/wayland )
	X? (
		x11-libs/libXcursor
		x11-libs/libXi
		x11-libs/libXrandr
	)
"
BDEPEND="app-text/scdoc dev-build/cmake virtual/pkgconfig"

QA_FLAGS_IGNORED="usr/bin/alacritty"

src_unpack() {
	git-r3_src_unpack
	cd "${S}" || die
	cargo_live_src_unpack
}

src_configure() {
	export ALACRITTY_PLASMA_TABS=1
	local myfeatures=( $(usex X x11 '') $(usev wayland) )
	cargo_src_configure --frozen --no-default-features --package alacritty
}

src_compile() {
	local page
	for page in extra/man/*.scd; do
		scdoc < "${page}" > "${page%.scd}" || die
	done
	cargo_src_compile
}

src_install() {
	dobin "$(cargo_target_dir)/alacritty"
	doman extra/man/*.[157]
	newbashcomp extra/completions/alacritty.bash alacritty
	dofishcomp extra/completions/alacritty.fish
	dozshcomp extra/completions/_alacritty
	domenu extra/linux/Alacritty.desktop
	newicon extra/logo/compat/alacritty-term.svg Alacritty.svg
	insinto /usr/share/metainfo
	doins extra/linux/org.alacritty.Alacritty.appdata.xml
	insinto /usr/share/alacritty/scripts
	doins -r scripts/*
	einstalldocs
}
