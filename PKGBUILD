# Maintainer: parvez
pkgname=ppd-rs
pkgver=0.1.0
pkgrel=1
pkgdesc="Ultra-low-RAM standalone Rust replacement for tuned-ppd and power-profiles-daemon"
arch=('x86_64' 'aarch64')
license=('MIT')
depends=('dbus' 'gcc-libs')
makedepends=('cargo')
optdepends=('polkit: non-root D-Bus profile switching authorization'
            'upower: real-time AC/battery D-Bus signal updates')
provides=('power-profiles-daemon')
conflicts=('power-profiles-daemon' 'tuned-ppd')
backup=('etc/ppd-rs.conf')

build() {
  cd "$startdir"
  CARGO_TARGET_DIR=target cargo build --release --locked
}

package() {
  cd "$startdir"
  make DESTDIR="$pkgdir" PREFIX=/usr install
  # Optional powerprofilesctl compatibility wrapper for third-party scripts
  ln -s ppd-rs "$pkgdir/usr/bin/powerprofilesctl"
}
