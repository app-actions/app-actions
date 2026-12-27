PREFIX ?= /usr/local
share = $(DESTDIR)$(PREFIX)/share
provider = ../../interfaces/io.github.app_actions.Provider1.xml

install:
	install -Dm755 timer.py $(DESTDIR)$(PREFIX)/bin/example-timer
	install -Dm644 -t $(share)/example-timer org.example.Timer.json $(provider)
	install -Dm644 -t $(share)/app-actions org.example.Timer.json
	install -Dm644 -t $(share)/applications org.example.Timer.desktop
	install -Dm644 -t $(share)/dbus-1/services org.example.Timer.service
	sed -i 's|@bin@|$(PREFIX)/bin|' $(share)/applications/org.example.Timer.desktop \
		$(share)/dbus-1/services/org.example.Timer.service

.PHONY: install
