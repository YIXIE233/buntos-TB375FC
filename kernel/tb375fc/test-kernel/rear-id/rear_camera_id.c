// SPDX-License-Identifier: GPL-2.0-only
// SPDX-FileCopyrightText: 2027 buntOS contributors
// One-shot identification on the TB375FC DT with an unbound OV13B10 at 4-0036.
// Power timings follow buntos_tablet/scripts/rear-camera/rear_camera_id.c.
#define pr_fmt(fmt) "rear-camera-id: " fmt

#include <linux/clk.h>
#include <linux/delay.h>
#include <linux/gpio/consumer.h>
#include <linux/i2c.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/pinctrl/consumer.h>
#include <linux/pm_runtime.h>
#include <linux/regulator/consumer.h>

static int read_id(struct i2c_adapter *adap, u8 addr, u16 reg, int len, u32 want)
{
	u8 index[] = { reg >> 8, reg & 0xff }, data[3];
	struct i2c_msg msgs[] = {
		{ .addr = addr, .len = sizeof(index), .buf = index },
		{ .addr = addr, .flags = I2C_M_RD, .len = len, .buf = data },
	};
	int ret = i2c_transfer(adap, msgs, ARRAY_SIZE(msgs));
	u32 id = 0;

	if (ret != ARRAY_SIZE(msgs)) {
		pr_info("0x%02x reg 0x%04x transfer=%d\n", addr, reg, ret);
		return 0;
	}
	for (int i = 0; i < len; i++)
		id = (id << 8) | data[i];
	pr_info("0x%02x reg 0x%04x = 0x%0*x %s\n", addr, reg, len * 2, id,
		id == want ? "MATCH" : "unexpected");
	return id == want;
}

static int identify(struct i2c_client *rear)
{
	struct device *dev = &rear->dev;
	struct i2c_adapter *adap = rear->adapter;
	const char * const names[] = { "dovdd", "dvdd", "avdd" };
	const int uv[] = { 1800000, 1200000, 2800000 };
	struct regulator *rails[ARRAY_SIZE(names)];
	struct gpio_desc *reset;
	struct pinctrl *pins;
	struct clk *mclk;
	struct i2c_client *dummy;
	int ret, n = 0, matches;

	/* Reserve only the two alternate addresses. Never take over a client. */
	for (int addr = 0x10; addr <= 0x11; addr++) {
		dummy = devm_i2c_new_dummy_device(dev, adap, addr);
		if (IS_ERR(dummy))
			return PTR_ERR(dummy);
	}
	for (int i = 0; i < ARRAY_SIZE(names); i++) {
		rails[i] = devm_regulator_get_optional(dev, names[i]);
		if (IS_ERR(rails[i]))
			return PTR_ERR(rails[i]);
		ret = regulator_get_voltage(rails[i]);
		pr_info("%s = %d uV\n", names[i], ret);
		if (ret < 0)
			return ret;
		if (abs(ret - uv[i]) > 100000)
			return -ERANGE;
	}
	mclk = devm_clk_get(dev, NULL);
	if (IS_ERR(mclk))
		return PTR_ERR(mclk);
	pr_info("MCLK = %lu Hz\n", clk_get_rate(mclk));
	if (clk_get_rate(mclk) != 24000000)
		return -ERANGE;
	reset = devm_gpiod_get(dev, "reset", GPIOD_OUT_HIGH);
	if (IS_ERR(reset))
		return PTR_ERR(reset);
	/* Only the sensor's MCLK pin. The adapter owns SCL and SDA. */
	pins = devm_pinctrl_get_select_default(dev);
	if (IS_ERR(pins))
		return PTR_ERR(pins);
	ret = clk_prepare_enable(mclk);
	if (ret)
		return ret;
	fsleep(5000);
	while (n < ARRAY_SIZE(rails)) {
		ret = regulator_enable(rails[n]);
		if (ret)
			goto off;
		n++;
		fsleep(n == ARRAY_SIZE(rails) ? 8000 : 5000);
	}
	ret = gpiod_set_value_cansleep(reset, 0);
	if (!ret) {
		fsleep(10000);
		matches = read_id(adap, 0x11, 0x03f0, 2, 0x13a0);
		matches += read_id(adap, 0x10, 0x300a, 3, 0x560d42);
		matches += read_id(adap, 0x36, 0x300a, 3, 0x560d42);
		pr_info("matches=%d\n", matches);
		if (matches != 1)
			ret = -ENODEV;
	}
	if (gpiod_set_value_cansleep(reset, 1))
		ret = -EIO;
off:
	while (n) {
		fsleep(1000);
		if (regulator_disable(rails[--n]))
			ret = -EIO;
	}
	fsleep(1000);
	clk_disable_unprepare(mclk);
	return ret;
}

static struct i2c_client *sensor(const char *compat)
{
	struct device_node *node = of_find_compatible_node(NULL, NULL, compat);
	struct i2c_client *client = node ? of_find_i2c_device_by_node(node) : NULL;

	of_node_put(node);
	return client;
}

static int __init rear_camera_id_init(void)
{
	struct i2c_client *front, *rear;
	void *group;
	int ret = -ENODEV;

	if (!of_machine_is_compatible("lenovo,tb375fc"))
		return -ENODEV;
	rear = sensor("ovti,ov13b10");
	front = sensor("smartsens,sc820cs");
	if (!rear || !front || rear->adapter->nr != 4 || rear->addr != 0x36 ||
	    front->adapter->nr != 9 || front->addr != 0x36 ||
	    !i2c_check_functionality(rear->adapter, I2C_FUNC_I2C))
		goto put;
	ret = -EBUSY;
	if (!device_trylock(&rear->dev))
		goto put;
	if (rear->dev.driver || !device_trylock(&front->dev))
		goto unlock;
	if (front->dev.driver && pm_runtime_suspended(&front->dev)) {
		group = devres_open_group(&rear->dev, NULL, GFP_KERNEL);
		ret = group ? identify(rear) : -ENOMEM;
		if (group)
			devres_release_group(&rear->dev, group);
	}
	device_unlock(&front->dev);
unlock:
	device_unlock(&rear->dev);
put:
	if (front)
		put_device(&front->dev);
	if (rear)
		put_device(&rear->dev);
	pr_info("end (%d)\n", ret);
	/* Do not leave a driver or module behind, even on a unique match. */
	return ret ?: -ECANCELED;
}
module_init(rear_camera_id_init);
MODULE_DESCRIPTION("TB375FC one-shot rear camera ID via hardware I2C4");
MODULE_LICENSE("GPL");
