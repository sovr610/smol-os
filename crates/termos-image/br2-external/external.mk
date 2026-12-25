include $(sort $(wildcard $(BR2_EXTERNAL_TERMOS_PATH)/package/*/*.mk))

# TermOS's patches to Buildroot's own packages. Not in BR2_GLOBAL_PATCH_DIR:
# each board has its own there, with the hashes of its kernel.
define TERMOS_LUA_PATCHES
	$(APPLY_PATCHES) $(@D) $(BR2_EXTERNAL_TERMOS_PATH)/patches/lua \*.patch
endef
LUA_POST_PATCH_HOOKS += TERMOS_LUA_PATCHES
