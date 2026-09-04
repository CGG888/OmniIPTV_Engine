# OpenWrt Makefile for OmniIPTV Engine
#
# Build for OpenWrt:
#   cd openwrt
#   make package/omniiptv-engine/compile
#
# Install:
#   make package/omniiptv-engine/install

include $(TOPDIR)/rules.mk

PKG_NAME:=omniiptv-engine
PKG_VERSION:=0.1.0
PKG_RELEASE:=1
PKG_BUILD_DEPENDS:=rust

PKG_SOURCE_URL:=https://github.com/omni-iptv/omni-iptv-engine
PKG_SOURCE:=$(PKG_NAME)-$(PKG_VERSION).tar.gz
PKG_HASH:=skip

include $(INCLUDE_DIR)/package.mk

define Package/omniiptv-engine
  SECTION:=net
  CATEGORY:=Network
  TITLE:=OmniIPTV Engine - IPTV Gateway
  URL:=https://github.com/omni-iptv/omni-iptv-engine
  MAINTAINER:=OmniIPTV Team
  DEPENDS:=+libpthread +libstdcpp +kmod-ipt-nat
  DESCRIPTION:=Next Generation Commercial IPTV Gateway
endef

define Package/omniiptv-engine/description
  OmniIPTV Engine provides IPTV streaming with zero-copy forwarding,
  FCC fast channel change, and multi-source failover.
endef

define Build/Configure
	# No configure needed for Rust
endef

define Build/Compile
	# Cross-compile with cargo
	cargo build --release --target $(RUSTC_TARGET) \
		--manifest-path $(PKG_BUILD_DIR)/omni-iptv-engine/Cargo.toml
endef

define Package/omniiptv-engine/install
	$(INSTALL_DIR) $(1)/usr/local/bin
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/target/$(RUSTC_TARGET)/release/omni-iptv-engine \
		$(1)/usr/local/bin/

	$(INSTALL_DIR) $(1)/etc/omniiptv
	$(INSTALL_CONF) $(PKG_BUILD_DIR)/config.toml.example \
		$(1)/etc/omniiptv/config.toml

	$(INSTALL_DIR) $(1)/etc/init.d
	$(INSTALL_BIN) ./omni-iptv-engine.init \
		$(1)/etc/init.d/omniiptv-engine
endef

define Package/omniiptv-engine/postinst
	#!/bin/sh
	[ -n "$${IPKG_INSTROOT}" ] && exit 0
	echo "Enabling OmniIPTV Engine service..."
	/etc/init.d/omniiptv-engine enabled || true
	/etc/init.d/omniiptv-engine start || true
endef

$(eval $(generic-package))
