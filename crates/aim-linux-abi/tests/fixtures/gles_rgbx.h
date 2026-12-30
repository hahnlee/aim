// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 AIM contributors

// Opaque ES2 window round trip for gles_triangle.c.
static void draw_opaque_window(EGLDisplay dpy, EGLConfig config, int srgb);

static int opaque_window(void) {
    EGLDisplay dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
    CHECK(eglInitialize(dpy, NULL, NULL), "RGB8 eglInitialize %x", eglGetError());
    // The stock GLSurfaceView chooser first applies EGL minima, then looks
    // for an exact RGBA match. The surface type defaults to EGL_WINDOW_BIT.
    const EGLint attrs[] = {EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8,
                            EGL_ALPHA_SIZE, 0, EGL_DEPTH_SIZE, 0, EGL_STENCIL_SIZE, 0,
                            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_NONE};
    EGLint count = 0;
    CHECK(eglChooseConfig(dpy, attrs, NULL, 0, &count) && count > 0, "count RGB8 configs");
    EGLConfig* configs = calloc(count, sizeof(*configs));
    CHECK(configs && eglChooseConfig(dpy, attrs, configs, count, &count), "choose RGB8 configs");
    EGLConfig config = NULL;
    for (EGLint i = 0; i < count; i++) {
        EGLint r, g, b, a;
        CHECK(eglGetConfigAttrib(dpy, configs[i], EGL_RED_SIZE, &r) &&
              eglGetConfigAttrib(dpy, configs[i], EGL_GREEN_SIZE, &g) &&
              eglGetConfigAttrib(dpy, configs[i], EGL_BLUE_SIZE, &b) &&
              eglGetConfigAttrib(dpy, configs[i], EGL_ALPHA_SIZE, &a), "query config sizes");
        if (r == 8 && g == 8 && b == 8 && a == 0) {
            config = configs[i];
            break;
        }
    }
    free(configs);
    EGLint visual;
    CHECK(config && eglGetConfigAttrib(dpy, config, EGL_NATIVE_VISUAL_ID, &visual) &&
          visual == AHARDWAREBUFFER_FORMAT_R8G8B8X8_UNORM, "RGB8 config with RGBX visual");

    draw_opaque_window(dpy, config, 0);
    draw_opaque_window(dpy, config, 1);
    CHECK(eglTerminate(dpy), "RGB8 terminate");
    printf("ok ES2 RGBX window swap, sampled pixels and alpha\n");
    return 0;
}

static void draw_opaque_window(EGLDisplay dpy, EGLConfig config, int srgb) {
    // A PRIVATE reader accepts the producer's RGBX format, which has no
    // public AImage format of its own. Sample the queued buffer on the GPU.
    AImageReader* reader = NULL;
    CHECK(AImageReader_newWithUsage(W, H, AIMAGE_FORMAT_PRIVATE,
                                   AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE,
                                   2, &reader) == AMEDIA_OK, "RGBX reader");
    ANativeWindow* window = NULL;
    CHECK(AImageReader_getWindow(reader, &window) == AMEDIA_OK, "RGBX reader window");
    const EGLint context_attrs[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext producer = eglCreateContext(dpy, config, EGL_NO_CONTEXT, context_attrs);
    const EGLint attrs[] = {EGL_GL_COLORSPACE_KHR, EGL_GL_COLORSPACE_SRGB_KHR, EGL_NONE};
    EGLSurface surface = eglCreateWindowSurface(dpy, config, window, srgb ? attrs : NULL);
    CHECK(producer != EGL_NO_CONTEXT && surface != EGL_NO_SURFACE &&
          eglMakeCurrent(dpy, surface, surface, producer), "RGB8 window current %x", eglGetError());
    glClearColor(1.0f, 0.5f, 0.0f, 0.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glEnable(GL_SCISSOR_TEST);
    glScissor(0, H - 8, W, 8);
    glClearColor(0.0f, 0.0f, 1.0f, 0.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glDisable(GL_SCISSOR_TEST);
    CHECK(eglSwapBuffers(dpy, surface) && glGetError() == GL_NO_ERROR,
          "ES2 RGBX swap %x", eglGetError());

    AImage* frame = NULL;
    CHECK(AImageReader_acquireNextImage(reader, &frame) == AMEDIA_OK, "acquire RGBX image");
    AHardwareBuffer* buffer = NULL;
    AHardwareBuffer_Desc desc;
    CHECK(AImage_getHardwareBuffer(frame, &buffer) == AMEDIA_OK, "queued RGBX buffer");
    AHardwareBuffer_describe(buffer, &desc);
    CHECK(desc.format == AHARDWAREBUFFER_FORMAT_R8G8B8X8_UNORM, "queued RGBX format %u", desc.format);

    const EGLint consumer_config_attrs[] = {EGL_ALPHA_SIZE, 8, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
                                           EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_NONE};
    EGLConfig consumer_config;
    EGLint count = 0;
    CHECK(eglChooseConfig(dpy, consumer_config_attrs, &consumer_config, 1, &count) && count == 1,
          "RGBX consumer config");
    const EGLint consumer_attrs[] = {EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE};
    EGLContext consumer = eglCreateContext(dpy, consumer_config, EGL_NO_CONTEXT, consumer_attrs);
    const EGLint surface_attrs[] = {EGL_WIDTH, W, EGL_HEIGHT, H, EGL_NONE};
    EGLSurface output = eglCreatePbufferSurface(dpy, consumer_config, surface_attrs);
    CHECK(consumer != EGL_NO_CONTEXT && output != EGL_NO_SURFACE &&
          eglMakeCurrent(dpy, output, output, consumer), "RGBX consumer current %x", eglGetError());
    EGLImageKHR image = eglCreateImageKHR(dpy, EGL_NO_CONTEXT, EGL_NATIVE_BUFFER_ANDROID,
                                          eglGetNativeClientBufferANDROID(buffer), NULL);
    CHECK(image != EGL_NO_IMAGE_KHR, "import queued RGBX %x", eglGetError());
    GLuint sample = glCreateProgram();
    glAttachShader(sample, shader(GL_VERTEX_SHADER, kQuadVertex));
    glAttachShader(sample, shader(GL_FRAGMENT_SHADER, kExternalFragment));
    glBindAttribLocation(sample, 0, "pos");
    glLinkProgram(sample);
    GLint linked;
    glGetProgramiv(sample, GL_LINK_STATUS, &linked);
    CHECK(linked, "RGBX sampling program");
    glUseProgram(sample);
    glUniform4f(glGetUniformLocation(sample, "rect"), 0, 0, 1, 1);
    GLuint texture;
    glGenTextures(1, &texture);
    glBindTexture(GL_TEXTURE_EXTERNAL_OES, texture);
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC target =
        (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)eglGetProcAddress("glEGLImageTargetTexture2DOES");
    CHECK(target, "glEGLImageTargetTexture2DOES");
    target(GL_TEXTURE_EXTERNAL_OES, (GLeglImageOES)image);
    static const float quad[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    glEnableVertexAttribArray(0);
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, quad);
    glViewport(0, 0, W, H);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    uint8_t pixels[W * H * 4];
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, pixels);
    CHECK(glGetError() == GL_NO_ERROR, "sample RGBX frame");
    // Row 0 in the queued buffer is Android's top. This round trip checks
    // the opaque pixels produced by the RGB8 window.
    CHECK(at(pixels, W * 4, W / 2, 0) == 0x0000ffff, "RGBX top row");
    // A linear copy would reduce the half green channel from 188 to 128.
    uint32_t bottom = at(pixels, W * 4, W / 2, H - 1);
    int green = (bottom >> 16) & 0xff;
    CHECK((bottom & 0xff00ffff) == 0xff0000ff && abs(green - (srgb ? 188 : 128)) <= 1,
          "RGBX %s bottom row %08x", srgb ? "sRGB" : "linear", bottom);
    glDeleteTextures(1, &texture);
    glDeleteProgram(sample);
    eglDestroyImageKHR(dpy, image);
    AImage_delete(frame);
    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroySurface(dpy, output);
    eglDestroyContext(dpy, consumer);
    eglDestroySurface(dpy, surface);
    eglDestroyContext(dpy, producer);
    AImageReader_delete(reader);
}
