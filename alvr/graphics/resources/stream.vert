#version 450

layout(push_constant) uniform Stream {
    mat4 transform;
    uint eye;
    uint mode;
    float alpha;
    float padding;
    vec4 red;
    vec4 green;
    vec4 blue;
} pc;

layout(location = 0) out vec2 uv;

void main() {
    uv = vec2(gl_VertexIndex & 1, gl_VertexIndex >> 1);
    gl_Position = pc.transform * vec4(uv.x - 0.5, 0.5 - uv.y, 0.0, 1.0);
    // Positive Vulkan viewport height. Source UV (0,0) remains top left.
    gl_Position.y = -gl_Position.y;
}
