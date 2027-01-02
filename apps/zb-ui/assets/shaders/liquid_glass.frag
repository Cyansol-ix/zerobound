#version 460 core
#include <flutter/runtime_effect.glsl>

// Real Optical Snell Refraction + Chromatic Dispersion Liquid Glass Filter
// Used via `BackdropFilter(filter: ui.ImageFilter.shader(shader))` on Impeller.
//
// Uniform layout (Flutter Impeller ImageFilter.shader contract):
// - float 0..1: uSize        (auto-populated by engine: filtered droplet size)
// - sampler 0:  uTexture     (auto-populated by engine: live backdrop + tab icons behind glass)
// - float 2:    uLift        (0.0 resting crystal lens .. 1.0+ lifted magnifying droplet)
// - float 3:    uVelocity    (normalized horizontal swipe velocity -1.0 .. 1.0)
// - float 4:    uRadiusRatio (cornerRadius / height, DPR-independent 0.08 .. 0.5)
// - float 5..7: uAccent      (accent RGB 0..1)
uniform vec2 uSize;
uniform sampler2D uTexture;
uniform float uLift;
uniform float uVelocity;
uniform float uRadiusRatio;
uniform vec3 uAccent;

out vec4 fragColor;

float sdRoundedBox(vec2 p, vec2 b, float r) {
  vec2 q = abs(p) - b + vec2(r);
  return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

vec4 sampleBackdrop(vec2 sampleUv) {
  vec2 clamped = clamp(sampleUv, vec2(0.002), vec2(0.998));
#ifdef IMPELLER_TARGET_OPENGLES
  clamped.y = 1.0 - clamped.y;
#endif
  return texture(uTexture, clamped);
}

void main() {
  vec2 safeSize = max(uSize, vec2(1.0));
  vec2 uv = FlutterFragCoord().xy / safeSize;

  // Aspect-normalized pill space: height = 1.0, width = aspect
  float aspect = safeSize.x / safeSize.y;
  vec2 aspectVec = vec2(aspect, 1.0);
  vec2 p = (uv - vec2(0.5)) * aspectVec;
  vec2 halfBox = aspectVec * 0.5;
  float r = clamp(uRadiusRatio, 0.08, 0.5);

  float dist = sdRoundedBox(p, halfBox, r);
  float edgeIn = max(-dist, 0.0);

  // Analytical outward SDF normal (2-tap finite difference)
  const float eps = 0.0025;
  float dx = sdRoundedBox(p + vec2(eps, 0.0), halfBox, r) - dist;
  float dy = sdRoundedBox(p + vec2(0.0, eps), halfBox, r) - dist;
  vec2 rawGrad = vec2(dx, dy);
  float gradLen = length(rawGrad);
  vec2 normal = gradLen > 1e-5 ? (rawGrad / gradLen) : vec2(0.0);

  float lift = clamp(uLift, 0.0, 1.25);

  // Curved glass dome bevel profile: flat convex core -> steeply curved refractive rim
  float bevelWidth = mix(0.20, 0.31, clamp(lift, 0.0, 1.0));
  float tBevel = clamp(edgeIn / bevelWidth, 0.0, 1.0);
  float domeSlope = pow(1.0 - tBevel, 1.6);

  // 1. Center convex lens magnification (pulls UVs gently toward droplet center)
  float mag = mix(0.045, 0.145, clamp(lift, 0.0, 1.0));
  vec2 centerOffset = -(uv - vec2(0.5)) * mag * (0.45 + 0.55 * tBevel);

  // 2. Real Snell bevel refraction: bends underlying icons/text/cards radially along glass rim
  vec2 bevelNormalUv = vec2(normal.x / max(aspect, 0.25), normal.y);
  float refractPower = mix(0.032, 0.105, clamp(lift, 0.0, 1.0));
  vec2 bevelOffset = -bevelNormalUv * domeSlope * refractPower;

  // 3. Fluid swipe inertia ripple
  vec2 velOffset = vec2(uVelocity * 0.016 * (0.35 + 0.65 * domeSlope), 0.0);

  vec2 uvG = uv + centerOffset + bevelOffset + velOffset;

  // 4. Physical 3-channel RGB chromatic dispersion (different refraction index per wavelength)
  float dispPower = mix(0.0045, 0.021, clamp(lift, 0.0, 1.0)) * pow(domeSlope, 1.15);
  vec2 dispVec = bevelNormalUv * dispPower;

  vec4 sG = sampleBackdrop(uvG);
  float chR = sampleBackdrop(uvG + dispVec).r;
  float chB = sampleBackdrop(uvG - dispVec).b;
  vec3 refracted = vec3(chR, sG.g, chB);

  // Un-premultiply safely before lighting adjustments, then re-premultiply at output
  float baseA = clamp(sG.a, 0.0, 1.0);
  vec3 baseRgb = baseA > 1e-4 ? clamp(refracted / baseA, 0.0, 1.0) : vec3(0.97, 0.99, 1.0);

  // Subtle internal glass clarity & cool water-drop tint
  vec3 glassTint = mix(vec3(0.96, 0.985, 1.0), mix(vec3(1.0), uAccent, 0.16), 1.0 - clamp(lift, 0.0, 1.0));
  vec3 col = mix(baseRgb, glassTint, mix(0.14, 0.06, clamp(lift, 0.0, 1.0)));

  // Delicate prismatic Fresnel sheen along the grazing bevel (CoolApk / Apple Liquid Glass look)
  vec2 normP = p / max(halfBox, vec2(0.001));
  float angle = (dot(normP, normP) > 1e-6 ? atan(normP.y, normP.x) : 0.0) + uVelocity * 0.45;
  float phase = angle * 2.0 + normP.x * 1.5 - normP.y * 0.9;
  vec3 prism = vec3(
    0.58 + 0.42 * cos(phase + 0.0),
    0.66 + 0.34 * cos(phase + 2.05),
    0.72 + 0.28 * cos(phase + 4.15)
  );
  float fresnelRim = pow(domeSlope, 2.2);
  col = mix(col, prism, fresnelRim * mix(0.10, 0.28, clamp(lift, 0.0, 1.0)));

  // Top curved glass specular highlight + bottom caustic bounce + crisp white glass edge
  float topArc = smoothstep(0.15, -0.95, normP.y) * pow(max(1.0 - abs(normP.x) * 0.55, 0.0), 2.0);
  float bottomBounce = smoothstep(0.32, 0.98, normP.y) * max(1.0 - abs(normP.x) * 0.65, 0.0);
  float outerCrisp = 1.0 - smoothstep(0.0, 0.045, edgeIn);

  col += vec3(1.0) * (topArc * mix(0.14, 0.28, clamp(lift, 0.0, 1.0)));
  col += vec3(0.95, 0.99, 1.0) * (bottomBounce * mix(0.08, 0.18, clamp(lift, 0.0, 1.0)));
  col += vec3(1.0) * (outerCrisp * mix(0.45, 0.78, clamp(lift, 0.0, 1.0)));
  col = clamp(col, 0.0, 1.0);

  // Output premultiplied RGBA (strictly rgb <= outAlpha)
  float outAlpha = max(baseA, mix(0.28, 0.22, clamp(lift, 0.0, 1.0)));
  outAlpha = clamp(outAlpha + outerCrisp * 0.45, 0.0, 1.0);
  fragColor = vec4(clamp(col * outAlpha, vec3(0.0), vec3(outAlpha)), outAlpha);
}
