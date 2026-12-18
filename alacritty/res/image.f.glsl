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

uniform sampler2D pixels;

void main() {
    FRAG_COLOR = SAMPLE(pixels, uv);
}
