defconfigs := $(notdir $(wildcard configs/*_defconfig))
boards := $(defconfigs:_defconfig=)

.PHONY: help $(boards) $(defconfigs)
help:
	@echo "make <board>            Build firmware in build/<board>/"
	@echo "make <board>_defconfig  Load the board defaults without building"
	@echo "Available boards: $(boards)"

$(boards): %: build/%/.config
	$(MAKE) -C build/$@

build/%/.config: configs/%_defconfig
	$(MAKE) $*_defconfig

$(defconfigs): %_defconfig:
	$(MAKE) -C buildroot BR2_EXTERNAL="$(CURDIR)" O="$(CURDIR)/build/$*" $@
