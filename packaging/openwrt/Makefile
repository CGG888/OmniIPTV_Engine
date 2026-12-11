# OpenWrt Makefile for OmniIPTV Engine (SDK / userspace builds).
#
# For the normal release path see `make-ipks.sh`, which packages a prebuilt
# static binary without an SDK. This Makefile stays for SDK-based builds:
#
#   cp -r packaging/openwrt /path/to/openwrt/package/omniiptv-engine
#   cd /path/to/openwrt && make package/omniiptv-engine/compile V=s
#
# The config file (/etc/omniiptv/config.toml) is NOT shipped: postinst renders
# it with the just-installed binary (`--config-export`), so the file always
# matches the installed schema; upgrades run `--config-migrate` instead.

include $(TOPDIR)/rules.mk

PKG_NAME:=omniiptv-engine
PKG_VERSION:=0.1.4
PKG_RELEASE:=1
PKG_BUILD_DEPENDS:=rust

PKG_SOURCE_PROTO:=git
PKG_SOURCE_URL:=https://github.com/CGG888/OmniIPTV_Engine.git
PKG_SOURCE_VERSION:=main
PKG_SOURCE:=$(PKG_NAME)-$(PKG_VERSION).tar.gz
PKG_HASH:=skip

include $(INCLUDE_DIR)/package.mk

define Package/omniiptv-engine
  SECTION:=net
  CATEGORY:=Network
  TITLE:=OmniIPTV Engine - IPTV Gateway
  URL:=https://github.com/CGG888/OmniIPTV_Engine
  MAINTAINER:=OmniIPTV Team
  # Static musl binary: no runtime library dependencies.
  DEPENDS:=
endef

define Package/omniiptv-engine/description
  OmniIPTV Engine provides IPTV streaming with zero-copy forwarding,
  FCC fast channel change, and multi-source failover.
endef

define Package/omniiptv-engine/conffiles
/etc/omniiptv/config.toml
endef

define Build/Configure
  # No configure step for a Rust binary.
endef

define Build/Compile
  $(CARGO) build --release --target $(RUSTC_TARGET) \
    --manifest-path $(PKG_BUILD_DIR)/Cargo.toml
endef

define Package/omniiptv-engine/install
  $(INSTALL_DIR) $(1)/usr/local/bin
  $(INSTALL_BIN) $(PKG_BUILD_DIR)/target/$(RUSTC_TARGET)/release/omniiptv-engine \
    $(1)/usr/local/bin/

  $(INSTALL_DIR) $(1)/etc/init.d
  $(INSTALL_BIN) ./omniiptv-engine.init $(1)/etc/init.d/omniiptv-engine

  $(INSTALL_DIR) $(1)/etc/omniiptv
endef

define Package/omniiptv-engine/postinst
  #!/bin/sh
  [ -n "$${IPKG_INSTROOT}" ] && exit 0
  CONF=/etc/omniiptv/config.toml
  PROG=/usr/local/bin/omniiptv-engine
  mkdir -p /etc/omniiptv
  if [ ! -f "$$CONF" ]; then
    "$$PROG" --config "$$CONF" --config-export "$$CONF" >/dev/null 2>&1 || true
  else
    "$$PROG" --config "$$CONF" --config-migrate >/dev/null 2>&1 || true
  fi
  /etc/init.d/omniiptv-engine enable >/dev/null 2>&1 || true
  /etc/init.d/omniiptv-engine restart >/dev/null 2>&1 || true
endef

define Package/omniiptv-engine/prerm
  #!/bin/sh
  case "$$1" in
    upgrade) ;;
    *)
      /etc/init.d/omniiptv-engine stop >/dev/null 2>&1 || true
      /etc/init.d/omniiptv-engine disable >/dev/null 2>&1 || true
      ;;
  esac
endef

$(eval $(call BuildPackage,omniiptv-engine))
