// SPDX-License-Identifier: GPL-2.0
/*
 * Out-of-tree Linux 6.12 platform driver for ruscv-ref-soc's custom vendor
 * DMA/IRQ accelerator IP (RefDmaAccel @ 0x1001_0000, PLIC source 16).
 *
 * Register layout matches docs/platforms/ruscv-ref-soc-registers.md §4.
 */

#include <linux/atomic.h>
#include <linux/completion.h>
#include <linux/dma-mapping.h>
#include <linux/interrupt.h>
#include <linux/io.h>
#include <linux/jiffies.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/platform_device.h>
#include <linux/slab.h>
#include <linux/types.h>

#define REG_DEV_ID		0x00
#define REG_VERSION		0x04
#define REG_SRC_ADDR		0x08
#define REG_DST_ADDR		0x10
#define REG_LEN			0x18
#define REG_CTRL		0x1C
#define REG_STATUS		0x20
#define REG_XOR_KEY		0x24
#define REG_CRC32		0x28
#define REG_XFER_COUNT		0x2C

#define DEV_ID_MAGIC		0x5256444DU
#define VERSION_EXPECTED	0x00010000U

#define CTRL_START		BIT(0)
#define CTRL_OP_SHIFT		1
#define CTRL_IRQ_EN		BIT(3)

#define OP_COPY			0U
#define OP_XOR_KEY		1U
#define OP_CRC32_COPY		2U

#define STATUS_DONE		BIT(0)
#define STATUS_ERR		BIT(1)
#define STATUS_IRQ_PENDING	BIT(2)

#define XFER_LEN		4096U
#define TEST_XOR_KEY		0xA55A3CC3U
#define XFER_TIMEOUT_MS		2000U

struct ruscv_ref_dma {
	struct device *dev;
	void __iomem *base;
	int irq;
	struct completion done;
	atomic_t irq_count;
	u32 last_status;
	void *src_cpu;
	dma_addr_t src_dma;
	void *dst_cpu;
	dma_addr_t dst_dma;
};

static u32 ref_ieee_crc32(const u8 *buf, size_t len)
{
	u32 crc = 0xFFFFFFFFU;
	size_t i;
	int b;

	for (i = 0; i < len; i++) {
		crc ^= buf[i];
		for (b = 0; b < 8; b++) {
			u32 mask = -(crc & 1U);

			crc = (crc >> 1) ^ (0xEDB88320U & mask);
		}
	}
	return ~crc;
}

static irqreturn_t ruscv_ref_dma_isr(int irq, void *data)
{
	struct ruscv_ref_dma *st = data;
	u32 status;

	status = readl(st->base + REG_STATUS);
	if (!(status & (STATUS_DONE | STATUS_ERR)))
		return IRQ_NONE;

	st->last_status = status;
	/* W1C clears DONE/ERR and deasserts the level-triggered PLIC IRQ 16. */
	writel(status & (STATUS_DONE | STATUS_ERR), st->base + REG_STATUS);
	atomic_inc(&st->irq_count);
	complete(&st->done);
	return IRQ_HANDLED;
}

static int run_one_transfer(struct ruscv_ref_dma *st, u32 op, u32 xor_key,
			    u32 *out_crc, const char *label)
{
	const u8 *src = st->src_cpu;
	const u8 *dst = st->dst_cpu;
	u8 *expected;
	u32 ctrl, hw_crc, sw_crc;
	unsigned long timeout;
	size_t i;
	int ret = 0;

	expected = kmalloc(XFER_LEN, GFP_KERNEL);
	if (!expected)
		return -ENOMEM;

	for (i = 0; i < XFER_LEN; i++) {
		u8 v = (u8)((i * 37U + op * 13U + 0x5AU) & 0xFFU);

		((u8 *)st->src_cpu)[i] = v;
		((u8 *)st->dst_cpu)[i] = (u8)(v ^ 0xFFU);
		if (op == OP_XOR_KEY) {
			u8 k = (u8)((xor_key >> ((i & 3U) * 8U)) & 0xFFU);

			expected[i] = v ^ k;
		} else {
			expected[i] = v;
		}
	}

	reinit_completion(&st->done);
	st->last_status = 0;

	writeq((u64)st->src_dma, st->base + REG_SRC_ADDR);
	writeq((u64)st->dst_dma, st->base + REG_DST_ADDR);
	writel(XFER_LEN, st->base + REG_LEN);
	writel(xor_key, st->base + REG_XOR_KEY);

	ctrl = CTRL_START | (op << CTRL_OP_SHIFT) | CTRL_IRQ_EN;
	/* Ensure source buffer writes are visible before starting DMA. */
	dma_wmb();
	writel(ctrl, st->base + REG_CTRL);

	timeout = wait_for_completion_timeout(&st->done,
					      msecs_to_jiffies(XFER_TIMEOUT_MS));
	if (timeout == 0) {
		dev_err(st->dev, "%s: DMA completion timeout (status=0x%08x)\n",
			label, readl(st->base + REG_STATUS));
		ret = -ETIMEDOUT;
		goto out;
	}

	/* Ensure DMA destination writes are observed after ISR completion. */
	dma_rmb();

	if (!(st->last_status & STATUS_DONE) || (st->last_status & STATUS_ERR)) {
		dev_err(st->dev, "%s: unexpected DMA status=0x%08x\n",
			label, st->last_status);
		ret = -EIO;
		goto out;
	}

	for (i = 0; i < XFER_LEN; i++) {
		if (dst[i] != expected[i]) {
			dev_err(st->dev,
				"%s: dst mismatch at %zu (got 0x%02x, exp 0x%02x)\n",
				label, i, dst[i], expected[i]);
			ret = -EIO;
			goto out;
		}
		if (src[i] != (u8)((i * 37U + op * 13U + 0x5AU) & 0xFFU)) {
			dev_err(st->dev, "%s: src buffer corrupted at %zu\n",
				label, i);
			ret = -EIO;
			goto out;
		}
	}

	sw_crc = ref_ieee_crc32(expected, XFER_LEN);
	hw_crc = readl(st->base + REG_CRC32);
	if (hw_crc != sw_crc) {
		dev_err(st->dev, "%s: CRC32 mismatch (hw=0x%08x sw=0x%08x)\n",
			label, hw_crc, sw_crc);
		ret = -EIO;
		goto out;
	}

	*out_crc = hw_crc;
	dev_info(st->dev, "%s: OK len=%u src_dma=%pad dst_dma=%pad crc32=0x%08x\n",
		 label, XFER_LEN, &st->src_dma, &st->dst_dma, hw_crc);

out:
	kfree(expected);
	return ret;
}

static int ruscv_ref_dma_probe(struct platform_device *pdev)
{
	struct ruscv_ref_dma *st;
	u32 dev_id, version, xfer_count, crc_copy = 0, crc_xor = 0, crc_crc = 0;
	int ret;

	st = devm_kzalloc(&pdev->dev, sizeof(*st), GFP_KERNEL);
	if (!st)
		return -ENOMEM;

	st->dev = &pdev->dev;
	init_completion(&st->done);
	atomic_set(&st->irq_count, 0);

	st->base = devm_platform_ioremap_resource(pdev, 0);
	if (IS_ERR(st->base))
		return PTR_ERR(st->base);

	dev_id = readl(st->base + REG_DEV_ID);
	version = readl(st->base + REG_VERSION);
	if (dev_id != DEV_ID_MAGIC || version != VERSION_EXPECTED) {
		dev_err(&pdev->dev,
			"unexpected DEV_ID=0x%08x VERSION=0x%08x (expected 0x%08x / 0x%08x)\n",
			dev_id, version, DEV_ID_MAGIC, VERSION_EXPECTED);
		return -ENODEV;
	}

	st->irq = platform_get_irq(pdev, 0);
	if (st->irq < 0)
		return st->irq;

	ret = dma_set_mask_and_coherent(&pdev->dev, DMA_BIT_MASK(64));
	if (ret)
		return ret;

	st->src_cpu = dma_alloc_coherent(&pdev->dev, XFER_LEN, &st->src_dma,
					 GFP_KERNEL);
	if (!st->src_cpu)
		return -ENOMEM;

	st->dst_cpu = dma_alloc_coherent(&pdev->dev, XFER_LEN, &st->dst_dma,
					 GFP_KERNEL);
	if (!st->dst_cpu) {
		ret = -ENOMEM;
		goto err_free_src;
	}

	ret = devm_request_irq(&pdev->dev, st->irq, ruscv_ref_dma_isr, 0,
			       "ruscv-ref-dma", st);
	if (ret) {
		dev_err(&pdev->dev, "request_irq(%d) failed: %d\n", st->irq, ret);
		goto err_free_dst;
	}

	ret = run_one_transfer(st, OP_COPY, 0, &crc_copy, "COPY");
	if (ret)
		goto err_free_irq;

	ret = run_one_transfer(st, OP_XOR_KEY, TEST_XOR_KEY, &crc_xor, "XOR_KEY");
	if (ret)
		goto err_free_irq;

	ret = run_one_transfer(st, OP_CRC32_COPY, 0, &crc_crc, "CRC32_COPY");
	if (ret)
		goto err_free_irq;

	xfer_count = readl(st->base + REG_XFER_COUNT);
	if (xfer_count < 3 || atomic_read(&st->irq_count) < 3) {
		dev_err(&pdev->dev,
			"unexpected counts: xfer_count=%u irqs=%d\n",
			xfer_count, atomic_read(&st->irq_count));
		ret = -EIO;
		goto err_free_irq;
	}

	platform_set_drvdata(pdev, st);
	pr_info("ruscv_ref_dma: SELFTEST PASS dev_id=0x%08x version=0x%08x transfers=3 xfer_count=%u irqs=%d virq=%d crc_copy=0x%08x crc_xor=0x%08x crc32=0x%08x\n",
		dev_id, version, xfer_count, atomic_read(&st->irq_count),
		st->irq, crc_copy, crc_xor, crc_crc);
	return 0;

err_free_irq:
	devm_free_irq(&pdev->dev, st->irq, st);
err_free_dst:
	dma_free_coherent(&pdev->dev, XFER_LEN, st->dst_cpu, st->dst_dma);
err_free_src:
	dma_free_coherent(&pdev->dev, XFER_LEN, st->src_cpu, st->src_dma);
	return ret;
}

static void ruscv_ref_dma_remove(struct platform_device *pdev)
{
	struct ruscv_ref_dma *st = platform_get_drvdata(pdev);

	devm_free_irq(&pdev->dev, st->irq, st);
	dma_free_coherent(&pdev->dev, XFER_LEN, st->dst_cpu, st->dst_dma);
	dma_free_coherent(&pdev->dev, XFER_LEN, st->src_cpu, st->src_dma);
}

static const struct of_device_id ruscv_ref_dma_of_match[] = {
	{ .compatible = "ruscv,ref-dma-accel" },
	{ }
};
MODULE_DEVICE_TABLE(of, ruscv_ref_dma_of_match);

static struct platform_driver ruscv_ref_dma_driver = {
	.probe = ruscv_ref_dma_probe,
	.remove = ruscv_ref_dma_remove,
	.driver = {
		.name = "ruscv_ref_dma",
		.of_match_table = ruscv_ref_dma_of_match,
	},
};
module_platform_driver(ruscv_ref_dma_driver);

MODULE_LICENSE("GPL");
MODULE_AUTHOR("ruscv-sim");
MODULE_DESCRIPTION("Reference custom vendor DMA/IRQ accelerator driver for ruscv-ref-soc");
