#version 460 core
#include <flutter/runtime_effect.glsl>

// Uniforms bound via FragmentShader.setFloat:
// 0..1: uSize (width, height in logical px)
// 2:    uLift (0.0 resting pill .. 1.0 lifted magnifying droplet)
// 3:    uVelocity (normalized horizontal drag velocity -1.0 .. 1.0)
// 4:    uRadius (corner radius in logical px)
// 5..7: uAccent (RGB 0..1)
uniform vec2 uSize;
uniform float uLift;
uniform float uVelocity;
uniform float uRadius;
uniform vec3 uAccent;

out vec4 fragColor;

float sdRoundedBox(vec2 p, vec2 b, float r) {
  vec2 q = abs(p) - b + vec2(r);
  return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

void main() {
  vec2 frag = FlutterFragCoord().xy;
  vec2 halfSize = max(uSize * 0.5, vec2(1.0));
  vec2 p = frag - halfSize;
  float r = min(uRadius, min(halfSize.x, halfSize.y));

  float dist = sdRoundedBox(p, halfSize - vec2(0.5), max(r - 0.5, 1.0));
  if (dist > 0.75) {
    fragColor = vec4(0.0);
    return;
  }

  // Normalized coordinates inside the glass droplet (-1 .. 1)
  vec2 n = p / halfSize;
  float edgePx = max(-dist, 0.0);

  // Smooth inner rim band where optical refraction & chromatic dispersion concentrate
  float rimThickness = mix(5.5, 9.5, uLift);
  float rimBand = 1.0 - smoothstep(0.0, rimThickness, edgePx);
  float outerCrisp = 1.0 - smoothstep(0.0, 1.8, edgePx);

  // Curvature angle around perimeter shifted slightly by drag velocity (guard center 0,0)
  float angle = (dot(n, n) > 1e-6 ? atan(n.y, n.x) : 0.0) + uVelocity * 0.45;

  // Prismatic chromatic dispersion (CoolApk / Apple Liquid Glass cyan-mint-gold-violet rim)
  float phase = angle * 2.0 + n.x * 1.4 - n.y * 0.9;
  vec3 prism = vec3(
    0.55 + 0.45 * cos(phase + 0.0),
    0.62 + 0.38 * cos(phase + 2.05),
    0.68 + 0.32 * cos(phase + 4.15)
  );
  // Subtle tint blend with app accent color
  vec3 dispersedRim = mix(prism, mix(vec3(0.76, 0.94, 1.0), uAccent, 0.35), 0.32);

  // Top & bottom curved specular glass reflections (Fresnel-like grazing light)
  float topArc = smoothstep(0.15, -0.95, n.y) * pow(1.0 - abs(n.x) * 0.55, 2.0);
  float bottomBounce = smoothstep(0.35, 0.98, n.y) * (1.0 - abs(n.x) * 0.65);

  // Clear refractive glass core: ultra-transparent when lifted so magnified icons shine through!
  vec3 glassBase = mix(vec3(0.95, 0.98, 1.0), mix(vec3(1.0), uAccent, 0.14), 1.0 - uLift);
  float centerAlpha = mix(0.24, 0.09, uLift);

  vec3 col = glassBase * centerAlpha;
  // Add chromatic dispersion along the thick refractive bevel
  float prismStrength = mix(0.18, 0.62, uLift) * pow(rimBand, 1.35);
  col += dispersedRim * prismStrength;

  // Bright top specular glass highlight & crisp 1.5px white outer rim
  col += vec3(1.0) * (topArc * mix(0.22, 0.36, uLift) + bottomBounce * mix(0.12, 0.24, uLift));
  col += vec3(1.0) * outerCrisp * mix(0.55, 0.85, uLift);

  // Soft anti-aliased edge mask
  float aa = 1.0 - smoothstep(-0.6, 0.65, dist);
  float outAlpha = clamp(centerAlpha + prismStrength * 0.78 + topArc * 0.22 + outerCrisp * 0.58, 0.0, 0.92) * aa;

  // Flutter runtime effects output premultiplied RGBA (strictly rgb <= alpha)
  fragColor = vec4(clamp(col * aa, vec3(0.0), vec3(outAlpha)), outAlpha);
}
