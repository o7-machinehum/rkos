################################################################################
#
# c2kitc
#
################################################################################

C2KITC_SITE = $(BR2_EXTERNAL_RKOS_PATH)/package/c2kit
C2KITC_SITE_METHOD = local
C2KITC_OVERRIDE_SRCDIR_RSYNC_EXCLUSIONS = --exclude=/target/ --exclude='*.sqlite3*' --exclude='*.updates/' --exclude='*.key'
C2KITC_DEPENDENCIES = libopenssl
C2KITC_CARGO_ENV = OPENSSL_DIR=$(STAGING_DIR)/usr \
	C2KIT_GIT_SOURCE="$(BR2_EXTERNAL_RKOS_PATH)"
C2KITC_CARGO_BUILD_OPTS = --package c2kitc

# The Rust musl target defaults to a static CRT. Use the shared target OpenSSL.
ifeq ($(BR2_TOOLCHAIN_USES_MUSL),y)
C2KITC_CARGO_BUILD_OPTS += \
	--config 'target."cfg(target_env = \"musl\")".rustflags = ["-Ctarget-feature=-crt-static"]'
endif

# Local sources skip Buildroot's Cargo vendoring step.
define C2KITC_CONFIGURE_CMDS
	cd $(@D) && $(TARGET_MAKE_ENV) $(PKG_COMMON_CARGO_ENV) \
		cargo fetch --locked --target $(RUSTC_TARGET_NAME)
endef

define C2KITC_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 \
		$(@D)/target/$(RUSTC_TARGET_NAME)/$(if $(BR2_ENABLE_DEBUG),debug,release)/c2kitc \
		$(TARGET_DIR)/usr/bin/c2kitc
	$(INSTALL) -D -m 0600 $(C2KITC_PKGDIR)/c2kitc.toml $(TARGET_DIR)/usr/share/c2kitc/c2kitc.toml
	ln -sf /config/c2kitc.toml $(TARGET_DIR)/etc/c2kitc.toml
endef

define C2KITC_INSTALL_INIT_SYSV
	$(INSTALL) -D -m 0755 $(C2KITC_PKGDIR)/S45c2kitc $(TARGET_DIR)/etc/init.d/S45c2kitc
endef

$(eval $(cargo-package))
