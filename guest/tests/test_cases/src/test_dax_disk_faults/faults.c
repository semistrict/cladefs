// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//
// Page faults of fs/dax on a file's extent of 2 MiB: what waits for a pinned folio, stores into a
// 2 MiB entry, and fsyncs racing the faults. test_dax_disk_faults.rs builds it into the guest's
// root filesystem and runs it on ext4, dax=always, over /dev/vext0.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define PAGE_SZ 4096UL
#define PMD_SZ  (2UL * 1024 * 1024)

static uint8_t expected_byte(unsigned int page_idx, uint8_t salt)
{
	return (uint8_t)(((page_idx * 37U) ^ salt ^ 0x5aU) & 0xffU);
}

static void *mmap_pmd_aligned(int fd, size_t len, int prot)
{
	size_t reserve = len + PMD_SZ;
	void *raw = mmap(NULL, reserve, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (raw == MAP_FAILED) {
		perror("mmap reserve");
		exit(1);
	}
	uintptr_t aligned = ((uintptr_t)raw + PMD_SZ - 1) & ~(PMD_SZ - 1);
	void *p = mmap((void *)aligned, len, prot, MAP_SHARED | MAP_FIXED, fd, 0);
	if (p == MAP_FAILED) {
		perror("mmap fixed");
		exit(1);
	}
	if (aligned > (uintptr_t)raw)
		munmap(raw, aligned - (uintptr_t)raw);
	uintptr_t tail = aligned + len;
	uintptr_t raw_end = (uintptr_t)raw + reserve;
	if (raw_end > tail)
		munmap((void *)tail, raw_end - tail);
	return p;
}

static long get_vma_rss_kb(void *addr)
{
	FILE *f = fopen("/proc/self/smaps", "r");
	if (!f)
		return -1;
	char line[512];
	uintptr_t target = (uintptr_t)addr;
	int in_vma = 0;
	long kb = 0;
	while (fgets(line, sizeof(line), f)) {
		unsigned long start, end;
		if (sscanf(line, "%lx-%lx ", &start, &end) == 2) {
			in_vma = (target >= start && target < end);
		} else if (in_vma && strncmp(line, "Rss:", 4) == 0) {
			sscanf(line + 4, "%ld", &kb);
			break;
		}
	}
	fclose(f);
	return kb;
}

static int create_file(const char *path, size_t len, uint8_t salt)
{
	int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
	if (fd < 0) {
		perror(path);
		exit(1);
	}
	if (fallocate(fd, 0, 0, (off_t)len) < 0 && errno != EOPNOTSUPP) {
		perror("fallocate");
		exit(1);
	}
	uint8_t *buf = malloc(len);
	if (!buf) {
		perror("malloc");
		exit(1);
	}
	for (unsigned int p = 0; p < len / PAGE_SZ; p++)
		memset(buf + (size_t)p * PAGE_SZ, expected_byte(p, salt), PAGE_SZ);
	size_t done = 0;
	while (done < len) {
		ssize_t n = write(fd, buf + done, len - done);
		if (n <= 0) {
			perror("write");
			exit(1);
		}
		done += (size_t)n;
	}
	free(buf);
	if (fsync(fd) < 0) {
		perror("fsync");
		exit(1);
	}
	return fd;
}

/*
 * Expected content of a test file: page p filled with expected_byte(p, salt)
 * as create_file() wrote it, then each write applied in order, so a later
 * write wins where two overlap.  Every case describes the files it wrote this
 * way and checks every byte of them before removing them.  Under --keep the
 * last round's files stay on disk and the description is printed as a KEEP
 * line, which --check-kept parses to check the same files again later, e.g.
 * after a reboot.
 */
#define EXPECT_MAX_WRITES 8

struct expect_write {
	size_t off;
	size_t len;
	uint8_t val;
};

struct file_expect {
	char name[64];
	char path[256];
	size_t size;
	uint8_t salt;
	unsigned int nr_writes;
	struct expect_write writes[EXPECT_MAX_WRITES];
};

static void expect_init(struct file_expect *e, const char *name,
			const char *path, size_t size, uint8_t salt)
{
	memset(e, 0, sizeof(*e));
	snprintf(e->name, sizeof(e->name), "%s", name);
	snprintf(e->path, sizeof(e->path), "%s", path);
	e->size = size;
	e->salt = salt;
}

static int expect_add_write(struct file_expect *e, size_t off, size_t len,
			    uint8_t val)
{
	if (e->nr_writes == EXPECT_MAX_WRITES || len == 0 ||
	    off > e->size || len > e->size - off)
		return -1;
	e->writes[e->nr_writes++] = (struct expect_write){ off, len, val };
	return 0;
}

static void expect_write(struct file_expect *e, size_t off, size_t len,
			 uint8_t val)
{
	if (expect_add_write(e, off, len, val) < 0) {
		fprintf(stderr, "expect_write: bad write %zu+%zu to %s\n",
			off, len, e->path);
		exit(1);
	}
}

/* Compare every byte of e->path with @e and report the first difference. */
static int expect_check(const struct file_expect *e)
{
	int fd = open(e->path, O_RDONLY);
	if (fd < 0) {
		printf("FAIL [%s]: open %s: %s\n", e->name, e->path,
		       strerror(errno));
		return 1;
	}
	struct stat st = { 0 };
	if (fstat(fd, &st) < 0 || (size_t)st.st_size != e->size) {
		printf("FAIL [%s]: %s has size %lld, expected %zu\n", e->name,
		       e->path, (long long)st.st_size, e->size);
		close(fd);
		return 1;
	}

	uint8_t *exp = malloc(e->size);
	uint8_t *got = malloc(e->size);
	if (!exp || !got) {
		perror("malloc");
		exit(1);
	}
	for (size_t p = 0; p < e->size / PAGE_SZ; p++)
		memset(exp + p * PAGE_SZ, expected_byte((unsigned int)p, e->salt),
		       PAGE_SZ);
	for (unsigned int i = 0; i < e->nr_writes; i++)
		memset(exp + e->writes[i].off, e->writes[i].val,
		       e->writes[i].len);

	int failed = 0;
	size_t done = 0;
	while (done < e->size) {
		ssize_t n = pread(fd, got + done, e->size - done, (off_t)done);
		if (n <= 0) {
			printf("FAIL [%s]: pread %s at %zu: %s\n", e->name,
			       e->path, done, n < 0 ? strerror(errno) : "EOF");
			failed = 1;
			break;
		}
		done += (size_t)n;
	}
	if (!failed && memcmp(exp, got, e->size) != 0) {
		size_t first = 0, bad = 0;
		for (size_t i = e->size; i-- > 0;) {
			if (exp[i] != got[i]) {
				first = i;
				bad++;
			}
		}
		printf("FAIL [%s]: %s differs in %zu bytes, first at %zu (page %zu): got 0x%02x exp 0x%02x\n",
		       e->name, e->path, bad, first, first / PAGE_SZ,
		       got[first], exp[first]);
		failed = 1;
	}
	free(exp);
	free(got);
	close(fd);
	return failed;
}

static void expect_print(const struct file_expect *e)
{
	printf("KEEP case=%s size=%zu salt=0x%02x writes=", e->name, e->size,
	       e->salt);
	if (!e->nr_writes)
		printf("-");
	for (unsigned int i = 0; i < e->nr_writes; i++)
		printf("%s%zu+%zu=0x%02x", i ? "," : "", e->writes[i].off,
		       e->writes[i].len, e->writes[i].val);
	printf(" path=%s\n", e->path);
}

/* Parse a line printed by expect_print(); anything before "KEEP case=" is skipped. */
static int expect_parse(const char *line, struct file_expect *e)
{
	const char *s = strstr(line, "KEEP case=");
	char writes[512];
	unsigned int salt;
	int pos = 0;

	memset(e, 0, sizeof(*e));
	if (!s || sscanf(s, "KEEP case=%63s size=%zu salt=0x%x writes=%511s path=%n",
			 e->name, &e->size, &salt, writes, &pos) != 4 || !pos)
		return -1;
	if (salt > 0xff || e->size == 0 || e->size % PAGE_SZ)
		return -1;
	e->salt = (uint8_t)salt;

	size_t len = strcspn(s + pos, "\r\n");
	if (len == 0 || len >= sizeof(e->path))
		return -1;
	memcpy(e->path, s + pos, len);

	if (strcmp(writes, "-") == 0)
		return 0;
	char *save = NULL;
	for (char *w = strtok_r(writes, ",", &save); w;
	     w = strtok_r(NULL, ",", &save)) {
		size_t off, wlen;
		unsigned int val;
		int end = 0;
		if (sscanf(w, "%zu+%zu=0x%x%n", &off, &wlen, &val, &end) != 3 ||
		    w[end] != '\0' || val > 0xff ||
		    expect_add_write(e, off, wlen, (uint8_t)val) < 0)
			return -1;
	}
	return 0;
}

/* --keep: leave each case's last-round files and print KEEP lines for them. */
static int g_keep = 0;
static struct file_expect g_kept[8];
static int g_nr_kept = 0;

/*
 * Finish a round's files: unless the round already failed, check every byte
 * of each.  Then remove them, or under --keep on a passing last round leave
 * them for case_result() to report.  Returns the round's updated failed flag.
 */
static int settle_files(int failed, int last_round,
			const struct file_expect *ex, int n)
{
	for (int i = 0; i < n && !failed; i++)
		failed = expect_check(&ex[i]);

	if (g_keep && last_round && !failed) {
		for (int i = 0; i < n; i++) {
			if (g_nr_kept == (int)(sizeof(g_kept) / sizeof(g_kept[0]))) {
				fprintf(stderr, "settle_files: too many kept files\n");
				exit(1);
			}
			g_kept[g_nr_kept++] = ex[i];
		}
		return 0;
	}
	for (int i = 0; i < n; i++)
		unlink(ex[i].path);
	return failed;
}

/* Print a case's PASS line followed by the KEEP lines of the files it left. */
static int case_result(const char *name, int failed)
{
	if (!failed) {
		printf("PASS [%s]\n", name);
		for (int i = 0; i < g_nr_kept; i++)
			expect_print(&g_kept[i]);
	}
	g_nr_kept = 0;
	return failed;
}

/*
 * --check-kept: read KEEP lines (other lines are ignored, so a whole earlier
 * log can be fed in) from stdin and check each file.  With @dir, each file is
 * looked up by its basename in @dir instead of by the path printed.
 */
static int run_check_kept(const char *dir)
{
	char line[2048];
	int ok = 0, bad = 0;

	while (fgets(line, sizeof(line), stdin)) {
		if (!strstr(line, "KEEP case="))
			continue;
		struct file_expect e;
		if (expect_parse(line, &e) < 0) {
			printf("FAIL: malformed KEEP line: %s", line);
			bad++;
			continue;
		}
		if (dir) {
			const char *base = strrchr(e.path, '/');
			char path[2 * sizeof(e.path)];
			int n = snprintf(path, sizeof(path), "%s/%s", dir,
					 base ? base + 1 : e.path);
			if (n < 0 || (size_t)n >= sizeof(e.path)) {
				printf("FAIL [%s]: %s is too long under %s\n",
				       e.name, e.path, dir);
				bad++;
				continue;
			}
			memcpy(e.path, path, (size_t)n + 1);
		}
		if (expect_check(&e)) {
			bad++;
		} else {
			printf("OK [%s] %s\n", e.name, e.path);
			ok++;
		}
	}
	printf("=== KEPT: %d ok, %d failed ===\n", ok, bad);
	return (bad || !ok) ? 1 : 0;
}

static int run_write_in_pmd_test(const char *dir)
{
	char p1[256];
	snprintf(p1, sizeof(p1), "%s/write_in_pmd", dir);
	int fd = create_file(p1, PMD_SZ, 0x77);

	volatile uint8_t *v1 = mmap_pmd_aligned(fd, PMD_SZ, PROT_READ | PROT_WRITE);
	volatile uint8_t x = v1[0];
	(void)x;
	long before_kb = get_vma_rss_kb((void *)v1);

	volatile uint8_t *v2 = mmap(NULL, PAGE_SZ, PROT_READ | PROT_WRITE,
				    MAP_SHARED, fd, PAGE_SZ);
	if (v2 == MAP_FAILED) {
		perror("mmap v2");
		return 1;
	}
	v2[0] = 0xee;
	long after_kb = get_vma_rss_kb((void *)v1);
	fsync(fd);

	int ok = (before_kb >= 2048 && after_kb >= 2048 && v1[PAGE_SZ] == 0xee);
	printf("[write_in_pmd] Rss before=%ld kB after=%ld kB val=0x%02x\n",
	       before_kb, after_kb, v1[PAGE_SZ]);

	munmap((void *)v2, PAGE_SZ);
	munmap((void *)v1, PMD_SZ);
	close(fd);

	int failed = 0;
	if (!ok) {
		printf("FAIL [write_in_pmd]\n");
		failed = 1;
	}
	struct file_expect ex;
	expect_init(&ex, "write_in_pmd", p1, PMD_SZ, 0x77);
	expect_write(&ex, PAGE_SZ, 1, 0xee);
	failed = settle_files(failed, 1, &ex, 1);
	return case_result("write_in_pmd", failed);
}

struct truncater_ctx {
	int fd;
	int error;
};

static void *truncater_thread(void *arg)
{
	struct truncater_ctx *c = arg;

	c->error = ftruncate(c->fd, PMD_SZ / 2) != 0;
	return NULL;
}

/*
 * A truncate to half of a pinned folio waits for the pin, and must go on once it
 * is gone, though another process keeps reading its own mapping of the folio.  A
 * mapping holds a reference too, so that the last pin's put is not the folio's
 * last, and wakes nobody: a waiter that only sleeps until the folio is free
 * sleeps for as long as the other process runs, with the inode's lock held.
 */
static int run_pinned_and_touched_test(const char *dir)
{
	static const char name[] = "pinned_touched_truncate";
	char path[256];
	snprintf(path, sizeof(path), "%s/%s", dir, name);

	const uint8_t salt = 0xb3;
	int failed = 0;
	int fd = create_file(path, PMD_SZ, salt);

	pid_t toucher = fork();
	if (toucher < 0) {
		perror("fork");
		exit(1);
	}
	if (toucher == 0) {
		volatile uint8_t *v = mmap_pmd_aligned(fd, PMD_SZ, PROT_READ);
		for (;;)
			(void)v[0];
	}

	volatile uint8_t *vm = mmap_pmd_aligned(fd, PMD_SZ, PROT_READ);
	int pfd[2];
	uint8_t page[PAGE_SZ];
	if (pipe(pfd) < 0) {
		perror(name);
		exit(1);
	}
	(void)vm[0];
	struct iovec iov = { .iov_base = (void *)(vm + PAGE_SZ), .iov_len = PAGE_SZ };
	if (vmsplice(pfd[1], &iov, 1, 0) != (ssize_t)PAGE_SZ) {
		perror("vmsplice");
		exit(1);
	}

	struct truncater_ctx ctx = { .fd = fd };
	const struct timespec pinned = { .tv_nsec = 100 * 1000000L };
	struct timespec limit;
	pthread_t th;
	pthread_create(&th, NULL, truncater_thread, &ctx);
	nanosleep(&pinned, NULL);
	if (pthread_tryjoin_np(th, NULL) == 0) {
		printf("FAIL [%s]: didn't wait for the pin\n", name);
		exit(1);
	}
	if (read(pfd[0], page, sizeof(page)) != (ssize_t)sizeof(page) ||
	    page[0] != expected_byte(1, salt)) {
		printf("FAIL [%s]: the pipe read 0x%02x\n", name, page[0]);
		failed = 1;
	}
	clock_gettime(CLOCK_REALTIME, &limit);
	limit.tv_sec += 5;
	int stuck = pthread_timedjoin_np(th, NULL, &limit);
	kill(toucher, SIGKILL);
	waitpid(toucher, NULL, 0);
	if (stuck) {
		printf("FAIL [%s]: still waiting 5 s after the pin went\n", name);
		failed = 1;
		pthread_join(th, NULL);
	}
	if (ctx.error) {
		printf("FAIL [%s]: the truncate failed\n", name);
		failed = 1;
	}
	close(pfd[0]);
	close(pfd[1]);
	munmap((void *)vm, PMD_SZ);
	fsync(fd);
	close(fd);

	struct file_expect ex;
	expect_init(&ex, name, path, PMD_SZ / 2, salt);
	failed = settle_files(failed, 1, &ex, 1);
	return case_result(name, failed);
}

struct fdatasync_race_ctx {
	int fd;
	int use_fdatasync;
	pthread_barrier_t *start;
	atomic_int *faulting;
	atomic_int *stop;
	atomic_long *syncs;
	atomic_long *overlap_syncs;
	atomic_int *err;
};

static void *fdatasync_racer_thread(void *arg)
{
	struct fdatasync_race_ctx *ctx = arg;
	pthread_barrier_wait(ctx->start);
	while (!atomic_load_explicit(ctx->stop, memory_order_acquire)) {
		int in_window = atomic_load_explicit(ctx->faulting, memory_order_acquire);
		int rc = ctx->use_fdatasync ? fdatasync(ctx->fd) : fsync(ctx->fd);
		if (rc != 0) {
			atomic_store(ctx->err, errno);
			break;
		}
		atomic_fetch_add_explicit(ctx->syncs, 1, memory_order_release);
		if (in_window && atomic_load_explicit(ctx->faulting, memory_order_acquire))
			atomic_fetch_add_explicit(ctx->overlap_syncs, 1, memory_order_release);
	}
	return NULL;
}

/*
 * Race fdatasync(2) / fsync(2) against 4 KiB DAX read and write page faults on
 * the same inode (board 19678).
 *
 * Each round starts from a fresh file (mapping->nrpages == 0) mapped at a
 * non-PMD-aligned offset (PAGE_SZ, length PMD_SZ - PAGE_SZ = 511 pages) so
 * every page touch takes dax_iomap_pte_fault() -> grab_mapping_entry() and
 * increments mapping->nrpages under xa_lock, while two peer threads spin in
 * fdatasync() and fsync() (file_write_and_wait_range -> mapping_needs_writeback ->
 * filemap_fdatawrite_wbc -> dax_writeback_mapping_range).
 *
 * Under the debug kernel (KCSAN + preempt=full), this hits the lockless read
 * of mapping->nrpages (and nearby lockless xarray / dirty-bitmap scans) reliably.
 */
static int run_dax_fsync_fault_race_test(const char *dir)
{
	const unsigned int rounds = 32;
	const size_t map_off = PAGE_SZ;
	const size_t map_len = PMD_SZ - PAGE_SZ;
	const unsigned int map_pages = (unsigned int)(map_len / PAGE_SZ);
	int failed = 0;
	long read_fdatasyncs = 0, read_fsyncs = 0;
	long write_fdatasyncs = 0, write_fsyncs = 0;
	long total_syncs = 0;
	unsigned long checksum = 0;

	for (unsigned int r = 0; r < rounds && !failed; r++) {
		int do_write = (r & 1U) != 0;
		uint8_t salt = (uint8_t)(0x40U + r);
		uint8_t write_val = (uint8_t)(0xa5U ^ r);
		char path[256];
		snprintf(path, sizeof(path), "%s/fsync_race_%u", dir, r);

		int fd = create_file(path, PMD_SZ, salt);
		int prot = do_write ? (PROT_READ | PROT_WRITE) : PROT_READ;
		uint8_t *v = mmap(NULL, map_len, prot, MAP_SHARED, fd, (off_t)map_off);
		if (v == MAP_FAILED) {
			perror("mmap fsync_race");
			exit(1);
		}

		pthread_barrier_t barrier;
		if (pthread_barrier_init(&barrier, NULL, 3) != 0) {
			perror("pthread_barrier_init");
			exit(1);
		}
		atomic_int faulting = 0;
		atomic_int stop = 0;
		atomic_long syncs[2] = { 0, 0 };
		atomic_long overlap_syncs[2] = { 0, 0 };
		atomic_int sync_err = 0;
		struct fdatasync_race_ctx ctx[2] = {
			{ .fd = fd, .use_fdatasync = 1, .start = &barrier, .faulting = &faulting,
			  .stop = &stop, .syncs = &syncs[0], .overlap_syncs = &overlap_syncs[0],
			  .err = &sync_err },
			{ .fd = fd, .use_fdatasync = 0, .start = &barrier, .faulting = &faulting,
			  .stop = &stop, .syncs = &syncs[1], .overlap_syncs = &overlap_syncs[1],
			  .err = &sync_err },
		};
		pthread_t th[2];
		for (int t = 0; t < 2; t++) {
			if (pthread_create(&th[t], NULL, fdatasync_racer_thread, &ctx[t]) != 0) {
				perror("pthread_create fsync_race");
				exit(1);
			}
		}

		pthread_barrier_wait(&barrier);
		for (unsigned int p = 0; p < map_pages; p++) {
			if (p == map_pages - 1)
				atomic_store_explicit(&faulting, 0, memory_order_release);

			size_t off = (size_t)p * PAGE_SZ;
			if (do_write) {
				memset(v + off, write_val, PAGE_SZ);
			} else {
				uint8_t got = ((volatile uint8_t *)v)[off];
				uint8_t exp = expected_byte(p + 1U, salt);
				if (got != exp) {
					printf("FAIL [dax_fsync_fault_race]: r=%u page=%u got 0x%02x exp 0x%02x\n",
					       r, p + 1U, got, exp);
					failed = 1;
					break;
				}
				checksum += got;
			}

			if (p == 0)
				atomic_store_explicit(&faulting, 1, memory_order_release);

			if (p == map_pages / 2) {
				/*
				 * Ensure both fdatasync and fsync workers actually overlap
				 * between the first and last page faults of this round.
				 */
				for (int wait = 0; wait < 500; wait++) {
					if (atomic_load_explicit(&sync_err, memory_order_acquire) != 0)
						break;
					if (atomic_load_explicit(&overlap_syncs[0], memory_order_acquire) > 0 &&
					    atomic_load_explicit(&overlap_syncs[1], memory_order_acquire) > 0)
						break;
					usleep(1000);
				}
			}
		}

		atomic_store_explicit(&faulting, 0, memory_order_release);
		atomic_store_explicit(&stop, 1, memory_order_release);
		for (int t = 0; t < 2; t++)
			pthread_join(th[t], NULL);
		pthread_barrier_destroy(&barrier);

		int err = atomic_load(&sync_err);
		if (err != 0) {
			printf("FAIL [dax_fsync_fault_race]: r=%u fdatasync/fsync errno=%d (%s)\n",
			       r, err, strerror(err));
			failed = 1;
		}
		total_syncs += atomic_load(&syncs[0]) + atomic_load(&syncs[1]);
		if (do_write) {
			write_fdatasyncs += atomic_load(&overlap_syncs[0]);
			write_fsyncs += atomic_load(&overlap_syncs[1]);
		} else {
			read_fdatasyncs += atomic_load(&overlap_syncs[0]);
			read_fsyncs += atomic_load(&overlap_syncs[1]);
		}

		if (do_write && fdatasync(fd) != 0) {
			printf("FAIL [dax_fsync_fault_race]: r=%u final fdatasync: %s\n",
			       r, strerror(errno));
			failed = 1;
		}

		munmap(v, map_len);
		close(fd);

		struct file_expect ex;
		expect_init(&ex, "dax_fsync_fault_race", path, PMD_SZ, salt);
		if (do_write)
			expect_write(&ex, map_off, map_len, write_val);
		failed = settle_files(failed, r == rounds - 1, &ex, 1);
	}

	if (!failed && (read_fdatasyncs == 0 || read_fsyncs == 0 ||
			write_fdatasyncs == 0 || write_fsyncs == 0)) {
		printf("FAIL [dax_fsync_fault_race]: missing overlapping syncs (read: fdatasync=%ld fsync=%ld; write: fdatasync=%ld fsync=%ld)\n",
		       read_fdatasyncs, read_fsyncs, write_fdatasyncs, write_fsyncs);
		failed = 1;
	}
	printf("[dax_fsync_fault_race] rounds=%u pages_per_round=%u syncs=%ld overlap(read=%ld/%ld write=%ld/%ld) checksum=%lu\n",
	       rounds, map_pages, total_syncs, read_fdatasyncs, read_fsyncs,
	       write_fdatasyncs, write_fsyncs, checksum);
	return case_result("dax_fsync_fault_race", failed);
}

int main(int argc, char **argv)
{
	const char *dir = "/mnt";
	int dir_given = 0;
	int check_kept = 0;
	for (int i = 1; i < argc; i++) {
		if (strcmp(argv[i], "--keep") == 0)
			g_keep = 1;
		else if (strcmp(argv[i], "--check-kept") == 0)
			check_kept = 1;
		else if (strncmp(argv[i], "--", 2) == 0) {
			fprintf(stderr, "usage: %s [--keep] [DIR]\n"
				"       %s --check-kept [DIR] < KEEP-lines\n",
				argv[0], argv[0]);
			return 2;
		} else {
			dir = argv[i];
			dir_given = 1;
		}
	}
	if (check_kept)
		return run_check_kept(dir_given ? dir : NULL);

	/* So that a case that hangs is the one after the last reported. */
	setvbuf(stdout, NULL, _IOLBF, 0);

	int failures = 0;
	failures += run_pinned_and_touched_test(dir);
	failures += run_write_in_pmd_test(dir);
	failures += run_dax_fsync_fault_race_test(dir);

	printf("=== SUMMARY: %d failures ===\n", failures);
	return failures ? 1 : 0;
}
