// The dotted R drawn by the GPU. The dots' rest positions, colours and sizes
// go up once; each frame sends the rotation and the draw order (back to
// front), and the vertex shader does the projection and shading that the 2D
// path does per dot in JavaScript.

export interface Dots {
  x: Float32Array;
  y: Float32Array;
  z: Float32Array;
  /** 1 front face, 0 back face, 2 extruded side. */
  face: Uint8Array;
  red: Float32Array;
  green: Float32Array;
  blue: Float32Array;
  /** Edge length in canvas pixels at unit perspective. */
  side: Float32Array;
}

export interface GlDots {
  /** Draws with the cos/sin of the view's yaw and pitch and `order` (far first). */
  draw(cy: number, sy: number, cp: number, sp: number, order: Uint32Array): void;
  dispose(): void;
}

const VERTEX = `
attribute vec3 pos;
attribute vec3 col;
attribute vec2 faceSide;
uniform vec4 rot;
uniform vec2 res;
uniform float scale;
varying vec4 color;
void main() {
  float X = pos.x * rot.x + pos.z * rot.y;
  float Z = -pos.x * rot.y + pos.z * rot.x;
  float Y = pos.y * rot.z - Z * rot.w;
  Z = pos.y * rot.w + Z * rot.z;
  float f = 46.0 / (46.0 + Z);
  vec2 p = res * 0.5 + vec2(X, Y) * f * scale;
  gl_Position = vec4(p.x / res.x * 2.0 - 1.0, 1.0 - p.y / res.y * 2.0, 0.0, 1.0);
  gl_PointSize = max(1.0, faceSide.y * f);
  float near = clamp((6.0 - Z) / 12.0, 0.0, 1.0);
  float light = faceSide.x > 1.5 ? 0.3 + 0.35 * near : faceSide.x > 0.5 ? 0.6 + 0.4 * near : 0.16 + 0.2 * near;
  color = vec4(col / 255.0 * light, light);
}`;

const FRAGMENT = `
precision mediump float;
varying vec4 color;
void main() { gl_FragColor = color; }`;

const OPTIONS: WebGLContextAttributes = {
  antialias: true, alpha: true, premultipliedAlpha: true, depth: false, stencil: false, powerPreference: "low-power",
};

function context(canvas: HTMLCanvasElement): WebGLRenderingContext | null {
  try {
    return canvas.getContext("webgl", OPTIONS);
  } catch {
    return null;
  }
}

/**
 * True when WebGL may run on the CPU (no GPU, or a blocklisted one): the 2D
 * path is cheaper there. WebKit hides the real renderer and reports "Apple
 * GPU" everywhere; that is true on a Mac, but on Linux (WebKitGTK) it could
 * be llvmpipe, which made the dots cost three times the 2D path, so an
 * unknown renderer off the Mac counts as software.
 */
function software(gl: WebGLRenderingContext): boolean {
  const info = gl.getExtension("WEBGL_debug_renderer_info");
  const name = String(gl.getParameter(info ? info.UNMASKED_RENDERER_WEBGL : gl.RENDERER) ?? "");
  if (/swiftshader|llvmpipe|softpipe|software|basic render/i.test(name)) return true;
  const mac = /Mac/.test(navigator.platform) || /Mac OS X/.test(navigator.userAgent);
  return /^(Apple GPU|WebKit WebGL)$/.test(name.trim()) && !mac;
}

/** Compiles the program; null if this GPU can't draw the dots. */
function program(gl: WebGLRenderingContext) {
  const range = gl.getParameter(gl.ALIASED_POINT_SIZE_RANGE) as Float32Array | null;
  if (!range || range[1] < 8 || software(gl)) return null;
  const shader = (type: number, src: string) => {
    const s = gl.createShader(type)!;
    gl.shaderSource(s, src);
    gl.compileShader(s);
    return gl.getShaderParameter(s, gl.COMPILE_STATUS) ? s : null;
  };
  const vs = shader(gl.VERTEX_SHADER, VERTEX);
  const fs = shader(gl.FRAGMENT_SHADER, FRAGMENT);
  if (!vs || !fs) return null;
  const prog = gl.createProgram()!;
  gl.attachShader(prog, vs);
  gl.attachShader(prog, fs);
  gl.linkProgram(prog);
  return gl.getProgramParameter(prog, gl.LINK_STATUS) ? { prog, vs, fs } : null;
}

// A canvas keeps the first kind of context it hands out, so WebGL is tried on
// a scratch canvas first; the R's own canvas gets WebGL only if that worked.
let supported: boolean | undefined;
function glWorks(): boolean {
  if (supported === undefined) {
    const gl = context(document.createElement("canvas"));
    supported = !!gl && !!program(gl);
    gl?.getExtension("WEBGL_lose_context")?.loseContext();
  }
  return supported;
}

/** A WebGL renderer for `dots` on `canvas`, or null where WebGL isn't available. */
export function glDots(canvas: HTMLCanvasElement, dots: Dots, scale: number): GlDots | null {
  const n = dots.x.length;
  if (n > 65535 || !glWorks()) return null;
  const gl = context(canvas);
  const compiled = gl && program(gl);
  if (!gl || !compiled) return null;
  const { prog, vs, fs } = compiled;
  gl.useProgram(prog);

  // Interleaved per dot: x y z, r g b, face side.
  const data = new Float32Array(n * 8);
  for (let i = 0; i < n; i++) {
    data.set([dots.x[i], dots.y[i], dots.z[i], dots.red[i], dots.green[i], dots.blue[i], dots.face[i], dots.side[i]], i * 8);
  }
  const vbo = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
  gl.bufferData(gl.ARRAY_BUFFER, data, gl.STATIC_DRAW);
  const attr = (name: string, size: number, offset: number) => {
    const loc = gl.getAttribLocation(prog, name);
    gl.enableVertexAttribArray(loc);
    gl.vertexAttribPointer(loc, size, gl.FLOAT, false, 32, offset * 4);
  };
  attr("pos", 3, 0);
  attr("col", 3, 3);
  attr("faceSide", 2, 6);
  const indices = new Uint16Array(n);
  const ibo = gl.createBuffer();
  gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, ibo);
  gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, indices.byteLength, gl.DYNAMIC_DRAW);
  const rot = gl.getUniformLocation(prog, "rot");
  gl.uniform2f(gl.getUniformLocation(prog, "res"), canvas.width, canvas.height);
  gl.uniform1f(gl.getUniformLocation(prog, "scale"), scale);
  gl.viewport(0, 0, canvas.width, canvas.height);
  gl.enable(gl.BLEND);
  // Source-over on premultiplied colour, as the 2D canvas composites.
  gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
  gl.clearColor(0, 0, 0, 0);

  return {
    draw(cy, sy, cp, sp, order) {
      if (gl.isContextLost()) return;
      indices.set(order);
      gl.bufferSubData(gl.ELEMENT_ARRAY_BUFFER, 0, indices);
      gl.uniform4f(rot, cy, sy, cp, sp);
      gl.clear(gl.COLOR_BUFFER_BIT);
      gl.drawElements(gl.POINTS, n, gl.UNSIGNED_SHORT, 0);
    },
    dispose() {
      gl.deleteBuffer(vbo);
      gl.deleteBuffer(ibo);
      gl.deleteProgram(prog);
      gl.deleteShader(vs);
      gl.deleteShader(fs);
    },
  };
}
