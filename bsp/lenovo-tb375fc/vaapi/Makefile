# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 buntOS contributors
#
# The VA-API driver for the MT6897 video decoder, and its test programs.
# Needs libva-dev and the kernel headers (linux-libc-dev).

CC ?= cc
CFLAGS ?= -O2 -g
WARN = -Wall -Wextra -Werror
VA_CFLAGS ?= $(shell pkg-config --cflags libva)
VA_LIBS ?= $(shell pkg-config --libs libva libva-drm)

all: mt6897_vdec_drv_video.so va-vp9-test ps-test av1-test

SRC = mt6897_va.c mt6897_ps.c mt6897_av1.c mt6897_soft.c
# Only its headers: the driver loads libavcodec when it needs it
AV_CFLAGS ?= $(shell pkg-config --cflags libavcodec 2>/dev/null)

mt6897_vdec_drv_video.so: $(SRC) mt6897_ps.h mt6897_av1.h mt6897_soft.h
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) $(AV_CFLAGS) -fPIC -fvisibility=hidden -shared -o $@ $(SRC) -lpthread -ldl

va-vp9-test: va-vp9-test.c
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -o $@ $< $(VA_LIBS)

# The parameter sets; needs no decoder
ps-test: ps-test.c mt6897_ps.c mt6897_ps.h
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -o $@ $<

# The headers of AV1 and the reference slots; needs no decoder
av1-test: av1-test.c mt6897_av1.c mt6897_av1.h
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -o $@ $<

test: ps-test av1-test
	./ps-test
	./av1-test

# A stand-in for the decoder: mock/test.sh compares the frames of all codecs without a tablet. Needs libavcodec-dev
mock: mock/mock-vdec.so mock/export-first.so mock/take-turns.so

mock/mock-vdec.so: mock/mock-vdec.c
	$(CC) $(CFLAGS) $(WARN) -Wno-maybe-uninitialized $(shell pkg-config --cflags libdrm) -fPIC -shared -o $@ $< $(shell pkg-config --libs libavcodec libavutil) -ldl

mock/export-first.so: mock/export-first.c
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -fPIC -shared -o $@ $< $(VA_LIBS) -ldl

mock/take-turns.so: mock/take-turns.c
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -fPIC -shared -o $@ $< $(VA_LIBS) -ldl

clean:
	rm -f mt6897_vdec_drv_video.so va-vp9-test ps-test av1-test mock/*.so

.PHONY: all mock test clean
