PREFIX ?= /usr
DESTDIR ?=

.PHONY: build install uninstall

build:
	cargo build --release

install:
	install -Dm755 target/release/ppd-rs "$(DESTDIR)$(PREFIX)/bin/ppd-rs"
	install -Dm644 data/ppd-rs.conf "$(DESTDIR)/etc/ppd-rs.conf"
	install -Dm644 data/ppd-rs.service "$(DESTDIR)$(PREFIX)/lib/systemd/system/ppd-rs.service"
	install -Dm644 data/dbus-1/system.d/org.freedesktop.UPower.PowerProfiles.conf \
		"$(DESTDIR)$(PREFIX)/share/dbus-1/system.d/org.freedesktop.UPower.PowerProfiles.conf"
	install -Dm644 data/dbus-1/system-services/org.freedesktop.UPower.PowerProfiles.service \
		"$(DESTDIR)$(PREFIX)/share/dbus-1/system-services/org.freedesktop.UPower.PowerProfiles.service"
	install -Dm644 data/polkit-1/actions/org.freedesktop.UPower.PowerProfiles.policy \
		"$(DESTDIR)$(PREFIX)/share/polkit-1/actions/org.freedesktop.UPower.PowerProfiles.policy"

uninstall:
	rm -f "$(DESTDIR)$(PREFIX)/bin/ppd-rs"
	rm -f "$(DESTDIR)$(PREFIX)/lib/systemd/system/ppd-rs.service"
	rm -f "$(DESTDIR)$(PREFIX)/share/dbus-1/system.d/org.freedesktop.UPower.PowerProfiles.conf"
	rm -f "$(DESTDIR)$(PREFIX)/share/dbus-1/system-services/org.freedesktop.UPower.PowerProfiles.service"
	rm -f "$(DESTDIR)$(PREFIX)/share/polkit-1/actions/org.freedesktop.UPower.PowerProfiles.policy"
