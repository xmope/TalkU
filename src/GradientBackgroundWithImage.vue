<script setup lang="ts">
import { ref, onMounted, onUnmounted, watch } from "vue";
import { info } from "@tauri-apps/plugin-log";
import type { Status } from "./types";

const props = defineProps<{
    status: Status;
}>();

const canvasRef = ref<HTMLCanvasElement | null>(null);

type RGB = [number, number, number];

const colors: Record<Status, RGB> = {
    disconnected: [0x28, 0x00, 0x00],
    connecting: [0x1d, 0x1a, 0x03],
    connected: [0x08, 0x2b, 0x09],
};

// Delay before the color transition starts, matching the 300ms shockwave pop
// delay in CustomSliderButton so the background gets "painted" as the
// shockwave expands.
const SHOCKWAVE_DELAY_MS = 300;
const TRANSITION_MS = 1500;

// Fixed canvas size: no resize handling, and no DPR cap so 1-LSB dither grain
// stays sharp at 1:1 physical pixels.
const WIDTH = 450;
const HEIGHT = 400;

const VERT = `#version 300 es
layout(location = 0) in vec2 aPos;
uniform vec2 uGradDir;
out float vT;
void main() {
    // Rotate the diagonal once per vertex; the rasterizer interpolates vT.
    vT = 0.5 + dot(aPos * 0.5, uGradDir);
    gl_Position = vec4(aPos, 0.0, 1.0);
}
`;

const FRAG = `#version 300 es
precision highp float;

in float vT;
uniform vec3 uColor;
out vec4 fragColor;

// Interleaved Gradient Noise: ALU-only, no sin()/driver-dependent precision.
float ign(vec2 p) {
    return fract(52.9829189 * fract(dot(p, vec2(0.06711056, 0.00583715))));
}

void main() {
    vec3 color = uColor * clamp(vT, 0.0, 1.0);

    // Triangular-PDF dithering with two decorrelated IGN samples hides 8-bit
    // banding without the heavy black/white speckles of uniform noise.
    float d1 = ign(gl_FragCoord.xy);
    float d2 = ign(gl_FragCoord.xy + vec2(47.0, 17.0));
    color += (d1 + d2 - 1.0) / 255.0;

    fragColor = vec4(color, 1.0);
}
`;

interface Ctx {
    gl: WebGL2RenderingContext;
    program: WebGLProgram;
    buffer: WebGLBuffer | null;
    uGradDir: WebGLUniformLocation;
    uColor: WebGLUniformLocation;
    from: RGB;
    target: RGB;
    current: RGB;
    progress: number;
    transitionStart: number;
    raf: number;
}

let ctx: Ctx | null = null;

function compileShader(
    gl: WebGL2RenderingContext,
    type: number,
    source: string,
): WebGLShader {
    const shader = gl.createShader(type)!;
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
        const log = gl.getShaderInfoLog(shader);
        gl.deleteShader(shader);
        throw new Error(log ?? "shader compile error");
    }
    return shader;
}

/**
 * Draw one frame. `progressOverride` (when non-null) skips advancing the
 * animation and draws with that exact raw progress; setTarget uses 0 for an
 * immediate redraw of the held color.
 */
function drawFrame(
    c: Ctx,
    now: number,
    progressOverride: number | null = null,
) {
    if (document.hidden) return;

    const raw =
        progressOverride ??
        (now < c.transitionStart
            ? 0
            : Math.min(1, (now - c.transitionStart) / TRANSITION_MS));
    if (progressOverride === null) c.progress = raw;

    // Ease in like the shockwave: fast at first, then decelerating. Interpolate
    // in 64-bit floats here instead of in the fragment shader.
    const eased = 1 - Math.pow(1 - raw, 3);
    for (let i = 0; i < 3; i++) {
        c.current[i] = c.from[i] + (c.target[i] - c.from[i]) * eased;
    }

    // Keep the angle in 64-bit floats on the CPU; modulo prevents long-uptime
    // precision drift in the shader.
    const angle = (now * 0.001 * 0.05) % (Math.PI * 2);
    const s = Math.sin(angle);
    const cos = Math.cos(angle);

    c.gl.uniform2f(c.uGradDir, 0.5 * (cos - s), -0.5 * (s + cos));
    c.gl.uniform3f(
        c.uColor,
        c.current[0] / 255,
        c.current[1] / 255,
        c.current[2] / 255,
    );
    c.gl.drawArrays(c.gl.TRIANGLES, 0, 3);
}

function frame(now: number) {
    const c = ctx;
    if (!c) return;
    if (document.hidden) {
        c.raf = 0;
        return;
    }

    drawFrame(c, now);
    c.raf = requestAnimationFrame(frame);
}

function onVisibilityChange() {
    const c = ctx;
    if (!c) return;
    if (document.hidden) {
        if (c.raf !== 0) {
            cancelAnimationFrame(c.raf);
            c.raf = 0;
        }
    } else if (c.raf === 0) {
        drawFrame(c, performance.now());
        c.raf = requestAnimationFrame(frame);
    }
}

function init() {
    const canvas = canvasRef.value;
    if (!canvas) return;
    const gl = canvas.getContext("webgl2", {
        antialias: false,
        depth: false,
        stencil: false,
        alpha: false,
    });
    if (!gl) return;

    const vs = compileShader(gl, gl.VERTEX_SHADER, VERT);
    const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAG);
    const program = gl.createProgram()!;
    gl.attachShader(program, vs);
    gl.attachShader(program, fs);
    gl.linkProgram(program);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
        const log = gl.getProgramInfoLog(program);
        gl.deleteProgram(program);
        throw new Error(log ?? "link error");
    }
    gl.useProgram(program);

    const buffer = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
    gl.bufferData(
        gl.ARRAY_BUFFER,
        new Float32Array([-1, -1, 3, -1, -1, 3]),
        gl.STATIC_DRAW,
    );
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);

    const dpr = window.devicePixelRatio || 1;
    canvas.width = Math.round(WIDTH * dpr);
    canvas.height = Math.round(HEIGHT * dpr);
    gl.viewport(0, 0, canvas.width, canvas.height);

    const target: RGB = [...colors[props.status]];
    ctx = {
        gl,
        program,
        buffer,
        uGradDir: gl.getUniformLocation(program, "uGradDir")!,
        uColor: gl.getUniformLocation(program, "uColor")!,
        from: [...target],
        target: [...target],
        current: [...target],
        progress: 1,
        transitionStart: performance.now(),
        raf: 0,
    };

    drawFrame(ctx, performance.now(), 1);
    document.addEventListener("visibilitychange", onVisibilityChange);
    ctx.raf = requestAnimationFrame(frame);
}

function setTarget(status: Status) {
    const c = ctx;
    if (!c) return;

    // Start from the color actually on screen, so rapid status changes (even
    // during the 300ms shockwave delay) never snap back to the old target.
    c.from = [...c.current];
    c.target = [...colors[status]];
    c.progress = 0;
    // Connecting waits for the shockwave pop before painting the background.
    c.transitionStart =
        performance.now() + (status === "connected" ? SHOCKWAVE_DELAY_MS : 0);

    // Zero-latency response: hold the exact from color until the transition
    // starts, without waiting for the next animation frame.
    drawFrame(c, performance.now(), 0);
}

onMounted(init);

onUnmounted(() => {
    info("[GradientBackgroundWithImage] unmounting, releasing WebGL resources");
    document.removeEventListener("visibilitychange", onVisibilityChange);
    const c = ctx;
    if (!c) return;
    cancelAnimationFrame(c.raf);
    c.gl.deleteBuffer(c.buffer);
    c.gl.deleteProgram(c.program);
    c.gl.getExtension("WEBGL_lose_context")?.loseContext();
    ctx = null;
});

watch(
    () => props.status,
    (s) => setTarget(s),
);
</script>

<template>
    <div class="gradient-bg">
        <canvas
            ref="canvasRef"
            class="gradient-canvas"
            width="450"
            height="400"
        ></canvas>
        <img src="./assets/world.svg" alt="" class="world" />
    </div>
</template>

<style scoped>
.gradient-bg {
    position: absolute;
    inset: 0;
    overflow: hidden;
    border-radius: 12px;
    background: transparent;
}

.gradient-canvas {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    display: block;
}

.world {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    box-sizing: border-box;
    pointer-events: none;
}
</style>
