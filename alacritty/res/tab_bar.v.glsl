#if defined(GLES2_RENDERER)
attribute vec2 aUV;
#if defined(GL_FRAGMENT_PRECISION_HIGH)
varying highp vec2 uv;
#else
varying mediump vec2 uv;
#endif
#else
in vec2 aUV;
out vec2 uv;
#endif

void main() {
    uv = aUV;
    // QImage's first row is the top of the viewport.
    gl_Position = vec4(aUV * vec2(2.0, -2.0) + vec2(-1.0, 1.0), 0.0, 1.0);
}
