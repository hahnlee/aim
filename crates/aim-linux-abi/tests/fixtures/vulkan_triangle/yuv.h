// Rendering to and sampling AHardwareBuffers.

// A triangle into an image whose memory is an AHardwareBuffer, read back
// through the buffer's CPU mapping.
static void ahb_triangle(void) {
    AHardwareBuffer_Desc desc = {.width = W,
                                 .height = H,
                                 .layers = 1,
                                 .format = AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
                                 .usage = AHARDWAREBUFFER_USAGE_GPU_COLOR_OUTPUT |
                                          AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE |
                                          AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN};
    AHardwareBuffer* ahb = NULL;
    CHECK(AHardwareBuffer_allocate(&desc, &ahb) == 0, "AHardwareBuffer_allocate");
    VkAndroidHardwareBufferFormatPropertiesANDROID fmt;
    VkDeviceMemory memory;
    VkImage image = import_image(ahb, VK_FORMAT_R8G8B8A8_UNORM,
                                 VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
                                 &memory, &fmt);
    CHECK(fmt.format == VK_FORMAT_R8G8B8A8_UNORM, "AHardwareBuffer format %d", fmt.format);
    VkImageView v = view_of(image);
    VkFramebuffer fb = framebuffer(v);
    VkCommandBuffer cmd = record(fb, 0.0f, 0.0f, 1.0f);
    double t0 = now_ns();
    submit_and_wait(cmd);
    printf("timing ahb frame (submit + wait) %.0f us\n", (now_ns() - t0) / 1e3);
    check_frame(ahb, 0x0000ffff, "AHardwareBuffer image");
    // The same memory exported again is the same buffer.
    VkMemoryGetAndroidHardwareBufferInfoANDROID gi = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_GET_ANDROID_HARDWARE_BUFFER_INFO_ANDROID,
        .memory = memory};
    AHardwareBuffer* again = NULL;
    VK(vkGetMemoryAndroidHardwareBufferANDROID(device, &gi, &again));
    CHECK(again == ahb, "exported buffer %p, imported %p", (void*)again, (void*)ahb);
    AHardwareBuffer_release(again);
    // Again on the family's second queue, after a semaphore the first
    // signals, with a command buffer from the family's pool.
    VkCommandBuffer cmd2 = record(fb, 0.0f, 1.0f, 0.0f);
    VkSemaphoreCreateInfo sci = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    VkSemaphore first;
    VK(vkCreateSemaphore(device, &sci, NULL, &first));
    VkSubmitInfo signal = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
                           .signalSemaphoreCount = 1,
                           .pSignalSemaphores = &first};
    VK(vkQueueSubmit(queue, 1, &signal, VK_NULL_HANDLE));
    VkFenceCreateInfo fci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkFence done;
    VK(vkCreateFence(device, &fci, NULL, &done));
    VkPipelineStageFlags stage = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    VkSubmitInfo second = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
                           .waitSemaphoreCount = 1,
                           .pWaitSemaphores = &first,
                           .pWaitDstStageMask = &stage,
                           .commandBufferCount = 1,
                           .pCommandBuffers = &cmd2};
    VK(vkQueueSubmit(queue2, 1, &second, done));
    VK(vkWaitForFences(device, 1, &done, VK_TRUE, UINT64_MAX));
    check_frame(ahb, 0x00ff00ff, "second queue");
    vkDestroyFence(device, done, NULL);
    vkDestroySemaphore(device, first, NULL);
    vkFreeCommandBuffers(device, pool, 1, &cmd2);
    printf("ok the graphics family's second queue, after a semaphore from the first\n");
    vkFreeCommandBuffers(device, pool, 1, &cmd);
    vkDestroyFramebuffer(device, fb, NULL);
    vkDestroyImageView(device, v, NULL);
    vkDestroyImage(device, image, NULL);
    vkFreeMemory(device, memory, NULL);
    AHardwareBuffer_release(ahb);
    printf("ok AHardwareBuffer image clear + triangle, read back on the CPU\n");
}

// A YUV AHardwareBuffer of the allocator's `format`, filled with one colour
// on the CPU, sampled through its external format and a Y'CbCr conversion
// with the suggested parameters, as HWUI draws video frames: the colour in
// RGB fills the target. The Cb and Cr values tell a swap apart (red, not
// blue).
static void yuv(uint32_t format, const char* what) {
    AHardwareBuffer_Desc desc = {.width = 40,
                                 .height = 30,
                                 .layers = 1,
                                 .format = format,
                                 .usage = AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE |
                                          AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN};
    AHardwareBuffer* ahb = NULL;
    CHECK(AHardwareBuffer_allocate(&desc, &ahb) == 0, "%s: allocate", what);
    AHardwareBuffer_Planes planes;
    CHECK(AHardwareBuffer_lockPlanes(ahb, AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN, -1, NULL,
                                     &planes) == 0 && planes.planeCount == 3,
          "%s: lockPlanes", what);
    // BT.601 narrow range: (Y, Cb, Cr) = (81, 90, 240) is red.
    const uint8_t value[3] = {81, 90, 240};
    for (int p = 0; p < 3; p++) {
        uint32_t sub = p ? 2 : 1;
        for (uint32_t y = 0; y < desc.height / sub; y++)
            for (uint32_t x = 0; x < desc.width / sub; x++)
                ((uint8_t*)planes.planes[p].data)[y * planes.planes[p].rowStride +
                                                  x * planes.planes[p].pixelStride] = value[p];
    }
    AHardwareBuffer_unlock(ahb, NULL);

    AHardwareBuffer* target_ahb = NULL;
    AHardwareBuffer_Desc td = {.width = W,
                               .height = H,
                               .layers = 1,
                               .format = AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
                               .usage = AHARDWAREBUFFER_USAGE_GPU_COLOR_OUTPUT |
                                        AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN};
    CHECK(AHardwareBuffer_allocate(&td, &target_ahb) == 0, "%s: target", what);
    VkAndroidHardwareBufferFormatPropertiesANDROID fmt, target_fmt;
    VkDeviceMemory memory, target_memory;
    VkImage target = import_image(target_ahb, VK_FORMAT_R8G8B8A8_UNORM,
                                  VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT, &target_memory,
                                  &target_fmt);
    VkImage image = import_image(ahb, VK_FORMAT_UNDEFINED, VK_IMAGE_USAGE_SAMPLED_BIT, &memory,
                                 &fmt);

    VkExternalFormatANDROID external = {.sType = VK_STRUCTURE_TYPE_EXTERNAL_FORMAT_ANDROID,
                                        .externalFormat = fmt.externalFormat};
    VkSamplerYcbcrConversionCreateInfo ci = {
        .sType = VK_STRUCTURE_TYPE_SAMPLER_YCBCR_CONVERSION_CREATE_INFO,
        .pNext = &external,
        .format = VK_FORMAT_UNDEFINED,
        .ycbcrModel = fmt.suggestedYcbcrModel,
        .ycbcrRange = fmt.suggestedYcbcrRange,
        .components = fmt.samplerYcbcrConversionComponents,
        .xChromaOffset = fmt.suggestedXChromaOffset,
        .yChromaOffset = fmt.suggestedYChromaOffset,
        .chromaFilter = VK_FILTER_NEAREST};
    VkSamplerYcbcrConversion conversion;
    VK(vkCreateSamplerYcbcrConversion(device, &ci, NULL, &conversion));
    VkSamplerYcbcrConversionInfo with = {.sType = VK_STRUCTURE_TYPE_SAMPLER_YCBCR_CONVERSION_INFO,
                                         .conversion = conversion};
    VkSamplerCreateInfo sci = {.sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
                               .pNext = &with,
                               .magFilter = VK_FILTER_NEAREST,
                               .minFilter = VK_FILTER_NEAREST,
                               .addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                               .addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                               .addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE};
    VkSampler sampler;
    VK(vkCreateSampler(device, &sci, NULL, &sampler));
    VkSamplerYcbcrConversionInfo view_with = with;
    VkImageViewCreateInfo vi = {.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                                .pNext = &view_with,
                                .image = image,
                                .viewType = VK_IMAGE_VIEW_TYPE_2D,
                                .format = VK_FORMAT_UNDEFINED,
                                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    VkImageView view;
    VK(vkCreateImageView(device, &vi, NULL, &view));

    VkDescriptorSetLayoutBinding b = {.binding = 0,
                                      .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                                      .descriptorCount = 1,
                                      .stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT,
                                      .pImmutableSamplers = &sampler};
    VkDescriptorSetLayoutCreateInfo dli = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 1,
        .pBindings = &b};
    VkDescriptorSetLayout set_layout;
    VK(vkCreateDescriptorSetLayout(device, &dli, NULL, &set_layout));
    VkPipelineLayoutCreateInfo pli = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
                                      .setLayoutCount = 1,
                                      .pSetLayouts = &set_layout};
    VkPipelineLayout sample_layout;
    VK(vkCreatePipelineLayout(device, &pli, NULL, &sample_layout));
    VkPipeline sample = graphics_pipeline(kFullVert, sizeof(kFullVert), kSampleFrag,
                                          sizeof(kSampleFrag), sample_layout);
    VkDescriptorPoolSize size = {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 3};
    VkDescriptorPoolCreateInfo dpi = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
                                      .maxSets = 1,
                                      .poolSizeCount = 1,
                                      .pPoolSizes = &size};
    VkDescriptorPool descriptors;
    VK(vkCreateDescriptorPool(device, &dpi, NULL, &descriptors));
    VkDescriptorSetAllocateInfo dai = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
                                       .descriptorPool = descriptors,
                                       .descriptorSetCount = 1,
                                       .pSetLayouts = &set_layout};
    VkDescriptorSet set;
    VK(vkAllocateDescriptorSets(device, &dai, &set));
    VkDescriptorImageInfo di = {.imageView = view,
                                .imageLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
    VkWriteDescriptorSet w = {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                              .dstSet = set,
                              .descriptorCount = 1,
                              .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                              .pImageInfo = &di};
    vkUpdateDescriptorSets(device, 1, &w, 0, NULL);

    VkImageView target_view = view_of(target);
    VkFramebuffer fb = framebuffer(target_view);
    VkCommandBufferAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                                      .commandPool = pool,
                                      .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                                      .commandBufferCount = 1};
    VkCommandBuffer cmd;
    VK(vkAllocateCommandBuffers(device, &ai, &cmd));
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    VK(vkBeginCommandBuffer(cmd, &bi));
    // The buffer comes from the CPU: acquired from the foreign family.
    VkImageMemoryBarrier acquire = {.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                                    .dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
                                    .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
                                    .newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                                    .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
                                    .dstQueueFamilyIndex = family,
                                    .image = image,
                                    .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                         VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT, 0, 0, NULL, 0, NULL, 1, &acquire);
    VkClearValue clear = {.color = {{0.0f, 0.0f, 0.0f, 1.0f}}};
    VkRenderPassBeginInfo rb = {.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO,
                                .renderPass = pass,
                                .framebuffer = fb,
                                .renderArea = {{0, 0}, {W, H}},
                                .clearValueCount = 1,
                                .pClearValues = &clear};
    vkCmdBeginRenderPass(cmd, &rb, VK_SUBPASS_CONTENTS_INLINE);
    vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, sample);
    vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, sample_layout, 0, 1, &set, 0,
                            NULL);
    vkCmdDraw(cmd, 3, 1, 0, 0);
    vkCmdEndRenderPass(cmd);
    VK(vkEndCommandBuffer(cmd));
    submit_and_wait(cmd);

    uint8_t* cpu = NULL;
    CHECK(AHardwareBuffer_lock(target_ahb, AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN, -1, NULL,
                               (void**)&cpu) == 0, "%s: lock target", what);
    AHardwareBuffer_Desc got;
    AHardwareBuffer_describe(target_ahb, &got);
    uint32_t centre = at(cpu, got.stride * 4, W / 2, H / 2);
    AHardwareBuffer_unlock(target_ahb, NULL);
    uint8_t r8 = centre >> 24, g8 = centre >> 16, b8 = centre >> 8;
    CHECK(r8 >= 235 && g8 <= 20 && b8 <= 20, "%s: sampled %08x, want red", what, centre);

    vkFreeCommandBuffers(device, pool, 1, &cmd);
    vkDestroyFramebuffer(device, fb, NULL);
    vkDestroyImageView(device, target_view, NULL);
    vkDestroyDescriptorPool(device, descriptors, NULL);
    vkDestroyPipeline(device, sample, NULL);
    vkDestroyPipelineLayout(device, sample_layout, NULL);
    vkDestroyDescriptorSetLayout(device, set_layout, NULL);
    vkDestroyImageView(device, view, NULL);
    vkDestroySampler(device, sampler, NULL);
    vkDestroySamplerYcbcrConversion(device, conversion, NULL);
    vkDestroyImage(device, image, NULL);
    vkFreeMemory(device, memory, NULL);
    vkDestroyImage(device, target, NULL);
    vkFreeMemory(device, target_memory, NULL);
    AHardwareBuffer_release(ahb);
    AHardwareBuffer_release(target_ahb);
    printf("ok %s AHardwareBuffer sampled through its external format: %08x\n", what, centre);
}
