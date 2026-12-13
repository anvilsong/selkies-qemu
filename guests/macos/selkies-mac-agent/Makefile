# SPDX-License-Identifier: Apache-2.0
#
# selkies-mac-agent build: x86_64 + arm64 slices and a universal binary.
#   make all    -> build/selkies-mac-agent-{x86_64,arm64} + build/selkies-mac-agent (universal)
#   make test   -> self-test/probe/version/check on native arm64 and Rosetta x86_64
#   make install/uninstall -> /usr/local/bin (use ../install.sh for LaunchAgent setup)
#   make clean

CC        := clang
MINOS     := 13.0
BUILD     := build
NAME      := selkies-mac-agent
ARCHS     := x86_64 arm64

WARN      := -Wall -Wextra -Wno-unused-parameter -Werror
CFLAGS    := -O2 $(WARN) -mmacosx-version-min=$(MINOS) -std=gnu11
OBJCFLAGS := -O2 $(WARN) -mmacosx-version-min=$(MINOS) -fobjc-arc
FRAMEWORKS := -framework Foundation -framework AppKit -framework CoreGraphics \
              -framework ScreenCaptureKit -framework CoreMedia -framework CoreVideo \
              -framework CoreAudio

C_SRCS    := sqff.c logging.c
M_SRCS    := main.m display.m capture.m clipboard.m
HDRS      := sqff.h display.h capture.h clipboard.h logging.h

UNIVERSAL := $(BUILD)/$(NAME)
SLICES    := $(foreach a,$(ARCHS),$(BUILD)/$(NAME)-$(a))
NATIVE    := $(shell uname -m)
PREFIX    ?= /usr/local
SUDO      = $(if $(filter 0,$(shell id -u)),,sudo)

.PHONY: all test clean verify install uninstall
.DEFAULT_GOAL := all

all: $(UNIVERSAL) verify

define ARCH_RULES
$(BUILD)/$(1)/%.o: %.c $(HDRS) | $(BUILD)/$(1)
	$$(CC) -arch $(1) $$(CFLAGS) -c $$< -o $$@

$(BUILD)/$(1)/%.o: %.m $(HDRS) | $(BUILD)/$(1)
	$$(CC) -arch $(1) $$(OBJCFLAGS) -c $$< -o $$@

$(BUILD)/$(1):
	@mkdir -p $$@

$(BUILD)/$(NAME)-$(1): $(addprefix $(BUILD)/$(1)/,$(C_SRCS:.c=.o) $(M_SRCS:.m=.o))
	$$(CC) -arch $(1) -mmacosx-version-min=$(MINOS) -fobjc-arc $$^ $(FRAMEWORKS) -o $$@
endef
$(foreach a,$(ARCHS),$(eval $(call ARCH_RULES,$(a))))

$(UNIVERSAL): $(SLICES)
	lipo -create $^ -output $@
	codesign -s - --force --timestamp=none $@

verify: $(UNIVERSAL)
	codesign --verify --strict --verbose=1 $(UNIVERSAL)
	@file $(UNIVERSAL)
	@lipo $(UNIVERSAL) -verify_arch x86_64 arm64 && echo "universal OK: x86_64 + arm64"
	@plutil -lint com.selkies.mac-agent.plist

test: $(UNIVERSAL)
	@echo "== $(NATIVE) (native) self-test =="
	./$(UNIVERSAL) --self-test
	@echo "== $(NATIVE) (native) probe =="
	./$(UNIVERSAL) --probe
	./$(UNIVERSAL) --version
	./$(UNIVERSAL) --check --no-video
ifeq ($(NATIVE),arm64)
	@echo "== x86_64 (Rosetta) self-test =="
	arch -x86_64 ./$(UNIVERSAL) --self-test
	@echo "== x86_64 (Rosetta) probe =="
	arch -x86_64 ./$(UNIVERSAL) --probe
	arch -x86_64 ./$(UNIVERSAL) --version
	arch -x86_64 ./$(UNIVERSAL) --check --no-video
endif

install: all
	$(SUDO) install -d -m 0755 $(PREFIX)/bin
	$(SUDO) install -m 0755 $(UNIVERSAL) $(PREFIX)/bin/$(NAME)

uninstall:
	$(SUDO) rm -f $(PREFIX)/bin/$(NAME)

clean:
	rm -rf $(BUILD)
