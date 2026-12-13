# SPDX-License-Identifier: Apache-2.0
#
# SelkiesAudio.driver - universal (x86_64 + arm64) CoreAudio AudioServerPlugIn bundle.
#   make all     -> build/SelkiesAudio.driver (ad-hoc signed, verified)
#   make test    -> build + run test_hal natively (arm64) AND under `arch -x86_64`
#   make install -> copy into /Library/Audio/Plug-Ins/HAL and restart coreaudiod
#   make uninstall -> remove the bundle and restart coreaudiod
#   make clean

CC       := clang
MINOS    := 13.0
BUILD    := build
ARCHS    := x86_64 arm64
ARCHFLAGS := $(foreach a,$(ARCHS),-arch $(a))

WARN     := -Wall -Wextra -Wno-unused-parameter -Werror
CFLAGS   := -O2 -std=gnu11 $(WARN) -mmacosx-version-min=$(MINOS) -fvisibility=hidden
FRAMEWORKS := -framework CoreFoundation -framework CoreAudio

BUNDLE   := $(BUILD)/SelkiesAudio.driver
BIN      := $(BUNDLE)/Contents/MacOS/SelkiesAudio
PLIST    := $(BUNDLE)/Contents/Info.plist
TEST     := $(BUILD)/test_hal
SRCS     := selkies_hal.c ringbuf.c pcm_writer.c
HDRS     := ringbuf.h pcm_writer.h
NATIVE   := $(shell uname -m)
INSTALL_DIR := /Library/Audio/Plug-Ins/HAL
SUDO     = $(if $(filter 0,$(shell id -u)),,sudo)

.PHONY: all test clean install uninstall verify
.DEFAULT_GOAL := all

all: $(BUILD)/.driver-signed verify

$(BIN): $(SRCS) $(HDRS)
	@mkdir -p $(dir $@)
	$(CC) $(ARCHFLAGS) $(CFLAGS) -bundle $(SRCS) $(FRAMEWORKS) -o $@

$(PLIST): Info.plist
	@mkdir -p $(dir $@)
	plutil -lint Info.plist
	cp Info.plist $@

$(BUILD)/.driver-signed: $(BIN) $(PLIST)
	codesign -s - --force --timestamp=none $(BUNDLE)
	@touch $@

verify: $(BUILD)/.driver-signed
	codesign --verify --strict --verbose=1 $(BUNDLE)
	@file $(BIN)
	@lipo $(BIN) -verify_arch x86_64 arm64 && echo "universal OK: x86_64 + arm64"
	@nm -gU $(BIN) | grep -q '_SelkiesAudioCreate$$' && echo "factory symbol OK: SelkiesAudioCreate"

$(TEST): test_hal.c ringbuf.c pcm_writer.c $(HDRS)
	@mkdir -p $(BUILD)
	$(CC) $(ARCHFLAGS) -O2 -std=gnu11 $(WARN) -mmacosx-version-min=$(MINOS) test_hal.c ringbuf.c pcm_writer.c $(FRAMEWORKS) -o $@

test: all $(TEST)
	@echo "== $(NATIVE) (native) test_hal =="
	./$(TEST) $(BUNDLE)
ifeq ($(NATIVE),arm64)
	@echo "== x86_64 (Rosetta) test_hal =="
	arch -x86_64 ./$(TEST) $(BUNDLE)
endif

install: all
	$(SUDO) rm -rf $(INSTALL_DIR)/SelkiesAudio.driver
	$(SUDO) cp -R $(BUNDLE) $(INSTALL_DIR)/
	$(SUDO) chown -R root:wheel $(INSTALL_DIR)/SelkiesAudio.driver
	$(SUDO) chmod -R u=rwX,go=rX $(INSTALL_DIR)/SelkiesAudio.driver
	$(SUDO) killall coreaudiod || true

uninstall:
	$(SUDO) rm -rf $(INSTALL_DIR)/SelkiesAudio.driver
	$(SUDO) killall coreaudiod || true

clean:
	rm -rf $(BUILD)
