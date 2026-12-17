/* Copyright 2026 The cladefs Authors. All rights reserved.
 * Use of this source code is governed by a BSD-style license that can be
 * found in the LICENSE file.
 *
 * The smallest fused guest (AGENTS.md: unkernel guests are fused Wasm64): a program linked into
 * the unkernel kernel. It checks what fusing must get right: its constructor ran, after the
 * kernel came up (it makes a system call); musl's symbols (memcmp, open, ...) don't collide with
 * the kernel's; and its system calls reach Linux (a file written and read back on the kernel's
 * tmpfs).
 */
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static int ctor_pid;

__attribute__((constructor)) static void before_main(void)
{
	ctor_pid = getpid();
}

int main(void)
{
	static const char msg[] = "written through the fused kernel";
	char back[sizeof(msg)] = {0};
	int fd;

	if (ctor_pid <= 0) {
		printf("FUSED-HELLO-FAIL constructor did not run under the kernel (pid %d)\n", ctor_pid);
		return 1;
	}
	fd = open("/tmp/fused", O_CREAT | O_RDWR | O_TRUNC, 0600);
	if (fd < 0 || write(fd, msg, sizeof(msg)) != (ssize_t)sizeof(msg) ||
	    pread(fd, back, sizeof(back), 0) != (ssize_t)sizeof(back) || memcmp(msg, back, sizeof(msg)) != 0) {
		printf("FUSED-HELLO-FAIL file round trip\n");
		return 1;
	}
	close(fd);
	printf("FUSED-HELLO-OK pid %d\n", getpid());
	fflush(stdout);
	return 0;
}
