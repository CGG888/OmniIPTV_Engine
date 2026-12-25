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
PKG_VERSION:=0.1.11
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
  DATA_ROOT=/overlay/omniiptv
  LEGACY=/root/om
  mkdir -p /etc/omniiptv "$$DATA_ROOT/lib/logos" "$$DATA_ROOT/logs" /var/lib /var/log
  /etc/init.d/omniiptv-engine stop >/dev/null 2>&1 || true
  if [ ! -L /var/lib/omniiptv ] && [ ! -e /var/lib/omniiptv ]; then ln -s "$$DATA_ROOT/lib" /var/lib/omniiptv; fi
  if [ ! -L /var/log/omniiptv ] && [ ! -e /var/log/omniiptv ]; then ln -s "$$DATA_ROOT/logs" /var/log/omniiptv; fi
  if [ -d "$$LEGACY" ]; then
    if [ -f "$$LEGACY/omniiptv.db" ] && [ ! -f "$$DATA_ROOT/lib/omniiptv.db" ]; then mv "$$LEGACY"/omniiptv.db* "$$DATA_ROOT/lib/" 2>/dev/null || true; fi
    if [ -d "$$LEGACY/logo" ]; then cp -a "$$LEGACY/logo/." "$$DATA_ROOT/lib/logos/" 2>/dev/null || true; fi
    if [ -d "$$LEGACY/log" ]; then mv "$$LEGACY"/log/* "$$DATA_ROOT/logs/" 2>/dev/null || true; fi
  fi
  if [ -f "$$CONF" ] && grep -qE '^path = "/root/om/omniiptv\.db"$$' "$$CONF"; then
    cp "$$CONF" "$$CONF.bak-datadir"
    sed -i -e 's|^path = "/root/om/omniiptv\.db"$$|path = "/var/lib/omniiptv/omniiptv.db"|' \
           -e 's|^dir = "/root/om/logo"$$|dir = "/var/lib/omniiptv/logos"|' \
           -e 's|^dir = "/root/om/log"$$|dir = "/var/log/omniiptv"|' "$$CONF"
  fi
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
