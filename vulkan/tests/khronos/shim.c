/* deqp-vk loads a Vulkan loader. This lets it load the driver alone. */
typedef void (*fn)(void); fn vk_icdGetInstanceProcAddr(void *, const char *);
__attribute__((visibility("default"))) fn vkGetInstanceProcAddr(void *i, const char *n) { return vk_icdGetInstanceProcAddr(i, n); }
