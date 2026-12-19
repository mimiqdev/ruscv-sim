/*
 * Minimal static /dev/mem helper for ruscv-ref-soc guest verification.
 *
 * Usage:
 *   ref_soc_mmio r32 <paddr>
 *   ref_soc_mmio r64 <paddr>
 *   ref_soc_mmio w32 <paddr> <val>
 *   ref_soc_mmio w64 <paddr> <val>
 */

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static void die(const char *msg)
{
	fprintf(stderr, "ref_soc_mmio: %s: %s\n", msg, strerror(errno));
	exit(1);
}

int main(int argc, char **argv)
{
	if (argc == 2 && strcmp(argv[1], "rdtime") == 0) {
		uint64_t t;
		__asm__ volatile("rdtime %0" : "=r"(t));
		printf("0x%016llx\n", (unsigned long long)t);
		return 0;
	}
	if (argc < 3) {
		fprintf(stderr, "usage: %s {r32|r64|w32|w64} <paddr> [val] | rdtime\n", argv[0]);
		return 2;
	}

	const char *op = argv[1];
	int is_read = (strcmp(op, "r32") == 0 || strcmp(op, "r64") == 0);
	int is_64 = (strcmp(op, "r64") == 0 || strcmp(op, "w64") == 0);
	if (!is_read && strcmp(op, "w32") != 0 && strcmp(op, "w64") != 0) {
		fprintf(stderr, "ref_soc_mmio: invalid op '%s'\n", op);
		return 2;
	}
	if (!is_read && argc < 4) {
		fprintf(stderr, "ref_soc_mmio: missing value for %s\n", op);
		return 2;
	}

	unsigned long long addr = strtoull(argv[2], NULL, 0);
	unsigned long long val = is_read ? 0 : strtoull(argv[3], NULL, 0);
	unsigned long long align = is_64 ? 8 : 4;
	if ((addr & (align - 1)) != 0) {
		fprintf(stderr, "ref_soc_mmio: address 0x%llx is not %llu-byte aligned\n", addr, align);
		return 2;
	}

	long page_size = sysconf(_SC_PAGESIZE);
	if (page_size <= 0)
		page_size = 4096;
	unsigned long long page_base = addr & ~((unsigned long long)page_size - 1);
	unsigned long long page_off = addr - page_base;

	int fd = open("/dev/mem", (is_read ? O_RDONLY : O_RDWR) | O_SYNC);
	if (fd < 0)
		die("open(/dev/mem)");

	void *map = mmap(NULL, (size_t)page_size,
			 is_read ? PROT_READ : (PROT_READ | PROT_WRITE),
			 MAP_SHARED, fd, (off_t)page_base);
	if (map == MAP_FAILED)
		die("mmap(/dev/mem)");

	if (is_read) {
		if (is_64) {
			uint64_t v = *(volatile uint64_t *)((uint8_t *)map + page_off);
			printf("0x%016llx\n", (unsigned long long)v);
		} else {
			uint32_t v = *(volatile uint32_t *)((uint8_t *)map + page_off);
			printf("0x%08x\n", v);
		}
	} else {
		if (is_64)
			*(volatile uint64_t *)((uint8_t *)map + page_off) = (uint64_t)val;
		else
			*(volatile uint32_t *)((uint8_t *)map + page_off) = (uint32_t)val;
	}

	munmap(map, (size_t)page_size);
	close(fd);
	return 0;
}
