// A path-traced room: every pixel follows light rays as they bounce. Move the pointer to move the lamp.
const int RAYS = 24, BOUNCES = 4;
uint seed;
float rnd() { seed = seed * 747796405u + 2891336453u; uint w = ((seed >> ((seed >> 28) + 4u)) ^ seed) * 277803737u; return float((w >> 22) ^ w) / 4294967296.0; }
vec3 lamp() { return iMouse.x > 0.0 ? vec3((iMouse.x / iResolution.x - 0.5) * 3.2, iMouse.y / iResolution.y * 1.7 + 0.1, 0.2) : vec3(1.1 * sin(iTime), 1.3, 0.6 * cos(iTime)); }
float ball(vec3 o, vec3 d, vec3 c, float r) { vec3 q = o - c; float b = dot(q, d), h = b * b - dot(q, q) + r * r; if (h < 0.0) return 1e9; h = sqrt(h); return -b - h > 1e-3 ? -b - h : (-b + h > 1e-3 ? -b + h : 1e9); }
// what a ray meets: how far, its side, its colour, the light it gives
float hit(vec3 o, vec3 d, out vec3 n, out vec3 col, out vec3 glow, out float shine) {
  vec3 size = vec3(2.0, 1.0, 2.6), c = vec3(0.0, 1.0, 0.0), q = o - c, k = (sign(d) * size - q) / d;
  float t = min(k.x, min(k.y, k.z)); glow = vec3(0.0); shine = 0.0; vec3 at = o + d * t;
  if (t == k.x) { n = vec3(-sign(d.x), 0, 0); col = d.x < 0.0 ? vec3(0.8, 0.15, 0.1) : vec3(0.15, 0.6, 0.2); }
  else if (t == k.y) { n = vec3(0, -sign(d.y), 0); col = d.y < 0.0 ? vec3(0.35 + 0.4 * mod(floor(at.x * 2.0) + floor(at.z * 2.0), 2.0)) : vec3(0.8); shine = d.y < 0.0 ? 0.15 : 0.0; }
  else { n = vec3(0, 0, -sign(d.z)); col = vec3(0.75); }
  float s = ball(o, d, vec3(-0.8, 0.45, 0.7), 0.45); if (s < t) { t = s; n = normalize(o + d * t - vec3(-0.8, 0.45, 0.7)); col = vec3(0.95); shine = 1.0; }
  s = ball(o, d, vec3(0.75, 0.35, 0.1), 0.35); if (s < t) { t = s; n = normalize(o + d * t - vec3(0.75, 0.35, 0.1)); col = vec3(0.2, 0.4, 0.9); shine = 0.1; }
  s = ball(o, d, lamp(), 0.14); if (s < t) { t = s; n = normalize(o + d * t - lamp()); col = vec3(0.0); glow = vec3(30.0, 24.0, 16.0); }
  return t;
}
vec3 around(vec3 n) { float z = 1.0 - 2.0 * rnd(), a = 6.2831853 * rnd(), r = sqrt(max(0.0, 1.0 - z * z)); return normalize(n + 0.999 * vec3(r * cos(a), r * sin(a), z)); }
void mainImage(out vec4 color, in vec2 pixel) {
  seed = uint(pixel.x) * 1973u + uint(pixel.y) * 9277u + uint(iFrame) * 26699u; vec3 sum = vec3(0.0);
  for (int i = 0; i < RAYS; i++) {
    vec2 p = (2.0 * (pixel + vec2(rnd(), rnd()) - 0.5) - iResolution) / iResolution.y; vec3 o = vec3(0.0, 1.0, -2.5), d = normalize(vec3(p, 1.4)), carry = vec3(1.0);
    for (int b = 0; b < BOUNCES; b++) {
      vec3 n, col, glow; float shine; float t = hit(o, d, n, col, glow, shine); o += d * t; 
      if (glow.x > 0.0) { if (b == 0 || shine < 0.0) sum += min(glow, vec3(1.5)); else sum += carry * min(glow, vec3(4.0)) * 0.0; break; }
      if (rnd() < shine) { d = reflect(d, n); o += n * 1e-3; vec3 a, e, g; float h; if (hit(o, d, a, e, g, h) > 0.0 && g.x > 0.0) { sum += carry; break; } continue; }
      carry *= col; o += n * 1e-3;
      vec3 l = lamp() + 0.14 * around(vec3(1e-4)) - o; float far = length(l); l /= far; vec3 a, e, g; float h; // the lamp, if nothing is before it
      if (dot(l, n) > 0.0 && hit(o, l, a, e, g, h) > far - 0.3 && g.x > 0.0) sum += carry * g * dot(l, n) * 0.0196 / (far * far) * 1.0;
      d = around(n);
    }
  }
  color = vec4(pow(sum / float(RAYS), vec3(0.4545)), 1.0);
}
