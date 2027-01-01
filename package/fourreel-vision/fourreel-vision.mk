################################################################################
#
# fourreel-vision
#
################################################################################

FOURREEL_VISION_SITE = $(BR2_EXTERNAL_RKOS_PATH)/package/fourreel-vision
FOURREEL_VISION_SITE_METHOD = local
FOURREEL_VISION_LICENSE = MIT
FOURREEL_VISION_LICENSE_FILES = LICENSE
FOURREEL_VISION_DEPENDENCIES = rockchip-rve

# Let GCC vectorize the bounded 16-bit stereo path costs on Cortex-A7.
define FOURREEL_VISION_BUILD_CMDS
	$(TARGET_CC) $(TARGET_CFLAGS) -O3 -std=c11 -Wall -Wextra \
		$(@D)/main.c $(@D)/capture.c $(@D)/record.c $(@D)/settings.c $(@D)/accelerometer.c \
		$(@D)/ipc.c $(@D)/commands.c $(@D)/images.c $(@D)/detection.c \
		$(@D)/exposure.c $(@D)/raw10.c $(@D)/depth.c $(@D)/stereo_sad.c $(@D)/slam.c \
		$(@D)/rve.c $(@D)/rve_memory.c \
		$(TARGET_LDFLAGS) -Wl,--gc-sections -lrve -lm -lpthread -ldl -o $(@D)/4reel-vision
endef

define FOURREEL_VISION_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/4reel-vision $(TARGET_DIR)/usr/bin/4reel-vision
	$(INSTALL) -D -m 0755 $(@D)/S80fourreel-vision $(TARGET_DIR)/etc/init.d/S80fourreel-vision
endef

$(eval $(generic-package))
