TRAFFIC_STATS_PACKAGE_DIR:=$(patsubst %/,%,$(dir $(realpath $(lastword $(MAKEFILE_LIST)))))
TRAFFIC_STATS_SOURCE_DIR?=$(realpath $(TRAFFIC_STATS_PACKAGE_DIR)/../..)

include $(TOPDIR)/rules.mk

PKG_NAME:=traffic-stats
PKG_VERSION:=1.2.0
PKG_RELEASE:=1
PKG_LICENSE:=GPL-3.0-only
RUST_SOURCE:=$(TRAFFIC_STATS_SOURCE_DIR)/rust
PKG_FILE_DEPENDS:=$(RUST_SOURCE)/Cargo.toml $(RUST_SOURCE)/Cargo.lock \
	$(RUST_SOURCE)/traffic-accounting $(RUST_SOURCE)/traffic-stats
PKG_BUILD_PARALLEL:=1

# SDK 构建可复用已安装的 musl 标准库, 普通 OpenWrt 构建沿用 feeds 的 Rust 工具链.
ifneq ($(TRAFFIC_STATS_EXTERNAL_RUST),1)
  PKG_BUILD_DEPENDS:=rust/host
endif

include $(INCLUDE_DIR)/package.mk
include $(TOPDIR)/feeds/packages/lang/rust/rust-package.mk

MAKE_PATH:=traffic-stats
# 即使在项目目录外用 SDK 构建, 产物中也不应写入构建机的绝对路径.
CARGO_RUSTFLAGS+=-Clink-self-contained=no -Lnative=$(STAGING_DIR)/usr/lib \
	--remap-path-prefix=$(TOPDIR)=/openwrt --remap-path-prefix=$(CARGO_HOME)=/cargo
CARGO_PKG_VARS+=SQLITE3_LIB_DIR=$(STAGING_DIR)/usr/lib \
	SQLITE3_INCLUDE_DIR=$(STAGING_DIR)/usr/include \
	TRAFFIC_STATS_PACKAGE_VERSION=$(PKG_VERSION) \
	CARGO_TARGET_DIR=$(PKG_BUILD_DIR)/target

define Package/traffic-stats
  SECTION:=net
  CATEGORY:=Network
  SOURCE:=openwrt/traffic-stats
  TITLE:=Per-device traffic accounting with nftables
  DEPENDS:=@(x86_64||aarch64) +libsqlite3 +libgcc +rpcd +ubus +uci +nftables-json
endef

define Package/traffic-stats/description
  Track WAN interface usage and per-device IPv4 and IPv6 traffic, with SQLite
  history, persistent sampling checkpoints, a procd-managed collector
  and a native Rust rpcd plugin.
endef

define Package/traffic-stats/conffiles
/etc/config/traffic-stats
endef

define Package/traffic-stats/postinst
#!/bin/sh
if [ -z "$${IPKG_INSTROOT}" ]; then
	/etc/init.d/rpcd reload
	/etc/init.d/traffic-stats restart
fi
endef

define Build/Prepare
	$(INSTALL_DIR) $(PKG_BUILD_DIR)/traffic-accounting $(PKG_BUILD_DIR)/traffic-stats
	$(CP) $(RUST_SOURCE)/Cargo.toml $(RUST_SOURCE)/Cargo.lock $(PKG_BUILD_DIR)/
	$(CP) $(RUST_SOURCE)/traffic-accounting/Cargo.toml $(RUST_SOURCE)/traffic-accounting/src $(PKG_BUILD_DIR)/traffic-accounting/
	$(CP) $(RUST_SOURCE)/traffic-stats/Cargo.toml $(RUST_SOURCE)/traffic-stats/src $(PKG_BUILD_DIR)/traffic-stats/
endef

define Build/Configure
endef

define Package/traffic-stats/install
	$(INSTALL_DIR) $(1)/usr/sbin $(1)/usr/libexec/rpcd $(1)/etc/config $(1)/etc/init.d $(1)/lib/upgrade/keep.d
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/traffic-statsd $(1)/usr/sbin/traffic-statsd
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/traffic-stats-rpc $(1)/usr/libexec/rpcd/traffic-stats
	$(INSTALL_CONF) ./files/traffic-stats.config $(1)/etc/config/traffic-stats
	$(INSTALL_BIN) ./files/traffic-stats.init $(1)/etc/init.d/traffic-stats
	$(INSTALL_DATA) ./files/traffic-stats.keep $(1)/lib/upgrade/keep.d/traffic-stats
endef

$(eval $(call RustBinPackage,traffic-stats))
$(eval $(call BuildPackage,traffic-stats))
