# This is free software, licensed under the Apache License, Version 2.0 .
#
# Source of truth for the iStore app entry. tools/istore-sync.py renders the
# release version into its PR branch; PKG_RELEASE is the metadata revision.

include $(TOPDIR)/rules.mk

PKG_VERSION:=0.1.8
PKG_RELEASE:=1

META_TITLE:=OmniIPTV Engine
META_DESCRIPTION:=面向 OpenWrt / Linux 的 IPTV 智能网关，把运营商组播与单播变成普通 HTTP 流；支持多网口多运营商线路、门户鉴权抓取、FCC 快速换台、EPG 与台标，并提供 LuCI 管理界面。
META_DESCRIPTION.en:=An IPTV gateway for OpenWrt / Linux that turns carrier multicast and unicast into plain HTTP streams, with multi-NIC multi-operator lines, portal authentication, FCC fast zapping, EPG/logos and a LuCI interface.
META_AUTHOR:=CGG888
META_DEPENDS:=+luci-app-omniiptv +omniiptv-engine
META_ARCH:=x86_64 aarch64
META_TAGS:=net service
META_LUCI_ENTRY:=/cgi-bin/luci/admin/services/omniiptv
META_WEBSITE:=https://cgg888.github.io/OmniIPTV_Engine/
META_TUTORIAL:=https://cgg888.github.io/OmniIPTV_Engine/guide.html

include ../../meta.mk

# call BuildPackage - OpenWrt buildroot signature
