obj-m += ruscv_ref_dma.o

KDIR ?= $(error KDIR must point to prepared Linux 6.12.120 build tree)
ARCH ?= riscv
CROSS_COMPILE ?= riscv64-linux-gnu-
KERNELRELEASE ?= 6.12.120-0-lts

all:
	$(MAKE) -C $(KDIR) M=$(CURDIR) ARCH=$(ARCH) CROSS_COMPILE=$(CROSS_COMPILE) KERNELRELEASE=$(KERNELRELEASE) modules

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) ARCH=$(ARCH) CROSS_COMPILE=$(CROSS_COMPILE) clean
