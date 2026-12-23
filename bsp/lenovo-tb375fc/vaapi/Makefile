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

all: mt6897_vdec_drv_video.so va-vp9-test ps-test

mt6897_vdec_drv_video.so: mt6897_va.c mt6897_ps.c mt6897_ps.h
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -fPIC -fvisibility=hidden -shared -o $@ mt6897_va.c mt6897_ps.c -lpthread

va-vp9-test: va-vp9-test.c
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -o $@ $< $(VA_LIBS)

# The parameter sets; needs no decoder
ps-test: ps-test.c mt6897_ps.c mt6897_ps.h
	$(CC) $(CFLAGS) $(WARN) $(VA_CFLAGS) -o $@ $<

test: ps-test
	./ps-test

clean:
	rm -f mt6897_vdec_drv_video.so va-vp9-test ps-test

.PHONY: all test clean
