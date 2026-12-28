<script setup lang="ts">
import { computed, ref, watch, onMounted, onUnmounted } from "vue";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import AppBar from "./AppBar.vue";
import CustomSliderButton from "./CustomSliderButton.vue";
import SocialLink from "./SocialLink.vue";
import ActiveUsers from "./ActiveUsers.vue";
import GradientBackgroundWithImage from "./GradientBackgroundWithImage.vue";
import ConnectionTimer from "./ConnectionTimer.vue";
import ErrorBox from "./ErrorBox.vue";
import { useMessageBox } from "./stores/messageBox";
import { useAudioCues } from "./stores/audioCues";
import { initialWindowState } from "./windowState";
import type { Status } from "./types";

const isRestored = initialWindowState.restored;
const status = ref<Status>(initialWindowState.status);

// Opaque fallback behind the WebGL canvas, so a failed WebGL context never
// exposes a transparent window frame.
const backgroundColors: Record<Status, string> = {
    disconnected: "#280000",
    connecting: "#1d1a03",
    connected: "#082b09",
};
const backgroundColor = computed(() => backgroundColors[status.value]);
const sliderRef = ref<InstanceType<typeof CustomSliderButton> | null>(null);
const { enabled: audioCues, load: loadAudioCues } = useAudioCues();
const {
    message: boxMessage,
    title: boxTitle,
    variant: boxVariant,
    confirmText: boxConfirmText,
    showCancel: boxShowCancel,
    show: boxShow,
    hide: boxHide,
    confirm: boxConfirm,
} = useMessageBox();

function onSliderError(message: string) {
    boxShow({
        message,
        title: "Connection failed",
        variant: "error",
        confirmText: "Retry",
        showCancel: true,
        onConfirm: () => sliderRef.value?.retryLastAction(),
    });
}

async function playSound(soundType: "connected" | "disconnected") {
    try {
        // Optional: stop currently playing audio before starting new cue
        await invoke("stop_audio");

        // Pass 'soundName' matching the Rust parameter name
        await invoke("play_audio", {
            soundName: soundType,
        });
    } catch (e) {
        console.error("Failed to play audio cue via Rust:", e);
    }
}

watch(status, (next, prev) => {
    if (prev === next) return;
    if (!audioCues.value) return;
    if (next === "connected") playSound("connected");
    else if (next === "disconnected") playSound("disconnected");
});

// Serialize status updates so rapid transitions (e.g. disconnected ->
// connecting -> connected) always reach Rust in order. Rust updates the tray
// icon as part of `set_ui_status`, deduplicating redundant swaps.
let statusSyncChain: Promise<void> = Promise.resolve();
function syncStatusToBackend(next: Status) {
    statusSyncChain = statusSyncChain
        .then(() => invoke<void>("set_ui_status", { status: next }))
        .catch((e) => console.error("failed to store UI status", e));
}

watch(status, (next) => {
    syncStatusToBackend(next);
});

let unlistenConnect: (() => void) | null = null;
let unlistenDisconnect: (() => void) | null = null;

const suppressContextMenu = (e: MouseEvent) => e.preventDefault();

onMounted(async () => {
    window.addEventListener("contextmenu", suppressContextMenu);
    loadAudioCues();
    if (isRestored && status.value === "connecting") {
        sliderRef.value?.reconcileConnecting();
    }
    unlistenConnect = await listen("game-connect", () => {
        sliderRef.value?.autoAction("connect");
    });
    unlistenDisconnect = await listen("game-disconnect", () => {
        sliderRef.value?.autoAction("disconnect");
    });
});

onUnmounted(() => {
    window.removeEventListener("contextmenu", suppressContextMenu);
    unlistenConnect?.();
    unlistenDisconnect?.();
});
</script>

<template>
    <main>
        <div
            class="app-main"
            data-tauri-drag-region="deep"
            :style="{ backgroundColor }"
        >
            <GradientBackgroundWithImage :status="status" />
            <AppBar />
            <CustomSliderButton
                ref="sliderRef"
                v-model:status="status"
                @error="onSliderError"
            />
            <ConnectionTimer :status="status" />
            <ActiveUsers :status="status" />
            <ErrorBox
                :open="boxMessage !== null"
                :title="boxTitle"
                :message="boxMessage || ''"
                :variant="boxVariant"
                :confirm-text="boxConfirmText"
                :show-cancel="boxShowCancel"
                @confirm="boxConfirm()"
                @cancel="boxHide()"
            />
            <div class="socials" :class="{ 'socials-slide': !isRestored }">
                <SocialLink
                    image="/discord.png"
                    alt="Discord"
                    link="https://discord.gg/mph7jETDv9"
                />
                <SocialLink
                    image="/github.png"
                    alt="GitHub"
                    link="https://github.com/JustYousefSameh/TalkU"
                />
            </div>
        </div>
    </main>
</template>

<style>
html,
body {
    margin: 0;
    overflow: hidden;
    height: 100%;
    user-select: none;
    -webkit-user-select: none;
}

:focus {
    outline: none;
}

:root {
    font-family: Inter, Avenir, Helvetica, Arial, sans-serif;
    font-size: 16px;
    line-height: 24px;
    font-weight: 400;

    font-synthesis: none;
    text-rendering: optimizeLegibility;
    -webkit-font-smoothing: antialiased;
    -moz-osx-font-smoothing: grayscale;
    -webkit-text-size-adjust: 100%;
}

.app-main {
    overflow: hidden;
    width: 100vw;
    height: 100vh;
    border-radius: 12px;
}

.socials {
    position: absolute;
    left: 16px;
    bottom: 16px;
    display: flex;
    gap: 12px;
}

.socials-slide {
    animation: slide-up 0.6s ease-out both;
}

@keyframes slide-up {
    from {
        transform: translateY(30px);
        opacity: 0;
    }
    to {
        transform: translateY(0);
        opacity: 1;
    }
}
</style>
