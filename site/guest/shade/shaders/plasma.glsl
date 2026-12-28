// Save this file (:w in vi) and the picture changes.
void mainImage(out vec4 color, in vec2 pixel) {
  vec2 p = (2.0 * pixel - iResolution) / iResolution.y;
  float v = sin(p.x * 3.0 + iTime) + sin(length(p) * 6.0 - 2.0 * iTime) + sin(p.y * 4.0 + iTime * 0.7);
  color = vec4(0.5 + 0.5 * cos(v + vec3(0.0, 2.0, 4.0)), 1.0);
}
