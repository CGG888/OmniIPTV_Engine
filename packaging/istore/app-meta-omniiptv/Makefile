# This is free software, licensed under the Apache License, Version 2.0 .
#
# Source of truth for the iStore app entry. tools/istore-sync.py renders the
# release version into its PR branch; PKG_RELEASE is the metadata revision.

include $(TOPDIR)/rules.mk

PKG_VERSION:=0.1.8
PKG_RELEASE:=1

META_TITLE:=OmniIPTV Engine
META_DESCRIPTION:=面向 OpenWrt 的 IPTV 智能网关，将运营商组播与单播源转换为 HTTP/RTSP 播放地址，并提供 LuCI 管理界面查看频道、订阅与运行状态。
META_DESCRIPTION.en:=An IPTV gateway for OpenWrt that turns carrier multicast and unicast sources into HTTP/RTSP playback and provides a LuCI interface for channels, subscriptions and status.
META_AUTHOR:=CGG888
META_DEPENDS:=+luci-app-omniiptv +omniiptv-engine
META_ARCH:=x86_64 aarch64
META_TAGS:=net service
META_LUCI_ENTRY:=/cgi-bin/luci/admin/services/omniiptv
META_WEBSITE:=https://cgg888.github.io/OmniIPTV_Engine/
META_TUTORIAL:=https://cgg888.github.io/OmniIPTV_Engine/guide.html

include ../../meta.mk

# call BuildPackage - OpenWrt buildroot signature
