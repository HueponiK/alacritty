#if defined(GLES2_RENDERER)
#if defined(GL_FRAGMENT_PRECISION_HIGH)
precision highp float;
#else
precision mediump float;
#endif
varying vec2 uv;
#define SAMPLE texture2D
#define FRAG_COLOR gl_FragColor
#else
in vec2 uv;
out vec4 FragColor;
#define SAMPLE texture
#define FRAG_COLOR FragColor
#endif

uniform sampler2D bar;

void main() {
    // Convert straight RGBA8 to the window surface's premultiplied alpha.
    vec4 color = SAMPLE(bar, uv);
    FRAG_COLOR = vec4(color.rgb * color.a, color.a);
}
