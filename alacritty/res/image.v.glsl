#if defined(GLES2_RENDERER)
attribute vec4 vertex;
#if defined(GL_FRAGMENT_PRECISION_HIGH)
varying highp vec2 uv;
#else
varying mediump vec2 uv;
#endif
#else
in vec4 vertex;
out vec2 uv;
#endif

uniform vec4 projection;

void main() {
    uv = vertex.zw;
    gl_Position = vec4(projection.xy + vertex.xy * projection.zw, 0.0, 1.0);
}
