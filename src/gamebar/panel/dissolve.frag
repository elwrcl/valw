#version 300 es
precision highp float;
uniform sampler2D panel;
uniform vec2 res;
uniform float block;    // cell size in buffer px; 1 = sharp
uniform float dim;      // the backdrop's darkness
uniform float grid;     // the cell lines' strength over the panel
out vec4 color;

void main() {
    // gl_FragCoord starts at the bottom-left; the panel at the top-left.
    vec2 frag = vec2(gl_FragCoord.x, res.y - gl_FragCoord.y);
    vec2 cell = floor(frag / block);
    ivec2 size = textureSize(panel, 0);
    ivec2 texel = clamp(ivec2((cell + 0.5) * block), ivec2(0), size - 1);
    // Premultiplied, like the compositor wants it.
    vec4 p = texelFetch(panel, texel, 0);
    if (block > 1.0 && p.a > 0.0) {
        vec2 inside = frag - cell * block;
        if (inside.x < 1.0 || inside.y < 1.0) {
            p = mix(p, vec4(p.a), grid);
        }
    }
    color = p + vec4(0.0, 0.0, 0.0, dim) * (1.0 - p.a);
}
