################################################################################
#
# fourreel-web
#
################################################################################

FOURREEL_WEB_SITE = $(BR2_EXTERNAL_RKOS_PATH)/package/fourreel-web
FOURREEL_WEB_SITE_METHOD = local
FOURREEL_WEB_LICENSE = MIT
FOURREEL_WEB_LICENSE_FILES = LICENSE
FOURREEL_WEB_OVERRIDE_SRCDIR_RSYNC_EXCLUSIONS = --exclude=/target/

# Local sources skip Buildroot's Cargo vendoring step.
define FOURREEL_WEB_CONFIGURE_CMDS
	cd $(@D) && $(TARGET_MAKE_ENV) $(PKG_COMMON_CARGO_ENV) \
		cargo fetch --locked --target $(RUSTC_TARGET_NAME)
endef

define FOURREEL_WEB_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 \
		$(@D)/target/$(RUSTC_TARGET_NAME)/$(if $(BR2_ENABLE_DEBUG),debug,release)/4reel-web \
		$(TARGET_DIR)/usr/bin/4reel-web
endef

define FOURREEL_WEB_INSTALL_INIT_SYSV
	$(INSTALL) -D -m 0755 $(FOURREEL_WEB_PKGDIR)/S85fourreel-web $(TARGET_DIR)/etc/init.d/S85fourreel-web
endef

$(eval $(cargo-package))
