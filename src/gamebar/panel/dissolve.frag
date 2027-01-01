#version 300 es
precision highp float;
uniform sampler2D panel;
uniform vec2 res;
uniform float block;    // cell size in buffer px; 1 = sharp
uniform float dim;      // the backdrop's darkness
uniform float grid;     // the cell lines' strength over the panel
uniform sampler2D cover; // the mosaic's colours, one texel per square
uniform vec4 spot;      // where the mosaic is: x, y, w, h in buffer px
uniform float cells;    // squares along a side: 32, fewer in a track change
uniform float gap;      // between squares, in buffer px
out vec4 color;

void main() {
    // gl_FragCoord starts at the bottom-left; the panel at the top-left.
    vec2 frag = vec2(gl_FragCoord.x, res.y - gl_FragCoord.y);
    vec2 cell = floor(frag / block);
    ivec2 size = textureSize(panel, 0);
    ivec2 texel = clamp(ivec2((cell + 0.5) * block), ivec2(0), size - 1);
    // Premultiplied, like the compositor wants it.
    vec4 p = texelFetch(panel, texel, 0);
    vec2 at = vec2(texel) + 0.5 - spot.xy;
    if (at.x > 0.0 && at.y > 0.0 && at.x < spot.z && at.y < spot.w) {
        vec2 side = spot.zw / cells;
        vec2 square = floor(at / side);
        // A blocky panel has no room for gaps.
        if (block > 1.0 || square == floor((at + gap) / side)) {
            ivec2 from = ivec2((square + 0.5) * 32.0 / cells);
            p = vec4(texelFetch(cover, min(from, ivec2(31)), 0).rgb, 1.0);
        }
    }
    if (block > 1.0 && p.a > 0.0) {
        vec2 inside = frag - cell * block;
        if (inside.x < 1.0 || inside.y < 1.0) {
            p = mix(p, vec4(p.a), grid);
        }
    }
    color = p + vec4(0.0, 0.0, 0.0, dim) * (1.0 - p.a);
}
