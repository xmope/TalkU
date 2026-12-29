<script setup lang="ts">
import { computed, ref, watch, onUnmounted, withDefaults } from "vue";
import { Copy, Check } from "lucide-vue-next";

const props = withDefaults(
    defineProps<{
        message: string;
        title?: string;
        variant?: "error" | "success";
        confirmText?: string;
        cancelText?: string;
        showCancel?: boolean;
        open?: boolean;
    }>(),
    {
        variant: "error",
        confirmText: "Retry",
        cancelText: "Cancel",
        showCancel: true,
        open: true,
    },
);

const emit = defineEmits<{
    (e: "confirm"): void;
    (e: "cancel"): void;
}>();

const icon = computed(() => (props.variant === "success" ? "✓" : "!"));
const isError = computed(() => props.variant === "error");
const copied = ref(false);
let copyTimer: number | undefined;

async function copyError() {
    try {
        await navigator.clipboard.writeText(props.message);
        copied.value = true;
        if (copyTimer !== undefined) window.clearTimeout(copyTimer);
        copyTimer = window.setTimeout(() => {
            copied.value = false;
            copyTimer = undefined;
        }, 1500);
    } catch {
        // Clipboard unavailable; ignore quietly.
    }
}

// Own the show/hide internally so the leave transition can play before the
// overlay unmounts (it must stay in the DOM long enough to animate out).
const visible = ref(props.open);

function onKeydown(e: KeyboardEvent) {
    if (e.key === "Escape" && visible.value) {
        e.preventDefault();
        emit("cancel");
    }
}

watch(
    () => props.open,
    (o) => {
        visible.value = o;
        copied.value = false;
        if (o) {
            window.addEventListener("keydown", onKeydown);
        } else {
            window.removeEventListener("keydown", onKeydown);
        }
    },
    { immediate: true },
);

onUnmounted(() => {
    window.removeEventListener("keydown", onKeydown);
    if (copyTimer !== undefined) window.clearTimeout(copyTimer);
});
</script>

<template>
    <Teleport to="body">
        <Transition name="popup">
            <div
                v-if="visible"
                class="popup-overlay"
                @click.self="emit('cancel')"
            >
                <div class="popup-box">
                    <div
                        class="popup-icon"
                        :class="{ success: !isError }"
                        aria-hidden="true"
                    >
                        {{ icon }}
                    </div>
                    <p v-if="title" class="popup-title">{{ title }}</p>
                    <p class="popup-message">{{ message }}</p>
                    <button
                        v-if="isError"
                        type="button"
                        class="btn-copy"
                        @click="copyError"
                    >
                        <Check v-if="copied" class="h-3.5 w-3.5" />
                        <Copy v-else class="h-3.5 w-3.5" />
                        <span>{{ copied ? "Copied" : "Copy error" }}</span>
                    </button>
                    <div class="popup-actions">
                        <button
                            v-if="showCancel"
                            type="button"
                            class="btn btn-cancel"
                            @click="emit('cancel')"
                        >
                            {{ cancelText }}
                        </button>
                        <button
                            type="button"
                            class="btn btn-confirm"
                            @click="emit('confirm')"
                        >
                            {{ confirmText }}
                        </button>
                    </div>
                </div>
            </div>
        </Transition>
    </Teleport>
</template>

<style scoped>
.popup-overlay {
    position: fixed;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    background: rgba(0, 0, 0, 0.55);
    border-radius: 12px;
    z-index: 2000;
}

.popup-box {
    width: 300px;
    max-width: 84vw;
    padding: 28px 24px 20px;
    border-radius: 24px;
    background: rgba(26, 26, 30, 0.35);
    backdrop-filter: blur(16px);
    border: 1px solid rgba(255, 255, 255, 0.12);
    box-shadow:
        0 12px 40px rgba(0, 0, 0, 0.6),
        inset 0 1px 0 rgba(255, 255, 255, 0.06);
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 14px;
}

.popup-icon {
    width: 52px;
    height: 52px;
    border-radius: 50%;
    background: radial-gradient(circle at 30% 25%, #ed4444 0%, #b81a15 70%);
    color: #fff;
    font-family: "Product Sans", "Roboto", sans-serif;
    font-size: 30px;
    font-weight: 700;
    line-height: 1;
    display: flex;
    align-items: center;
    justify-content: center;
    box-shadow: 0 4px 18px rgba(184, 26, 21, 0.45);
}

.popup-icon.success {
    background: radial-gradient(circle at 30% 25%, #2aa84f 0%, #176037 70%);
    box-shadow: 0 4px 18px rgba(35, 164, 70, 0.45);
}

.popup-title {
    margin: 0;
    color: #f4f4f8;
    font-family: "Roboto", sans-serif;
    font-size: 16px;
    font-weight: 700;
    text-align: center;
}

.popup-message {
    margin: 0;
    color: #d6d6db;
    font-family: "Roboto", sans-serif;
    font-size: 14px;
    line-height: 1.5;
    text-align: center;
    word-break: break-word;
    max-height: 104px;
    overflow-y: auto;
}

.popup-actions {
    display: flex;
    gap: 12px;
    width: 100%;
}

.btn-copy {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 4px 10px;
    border: 1px solid rgba(255, 255, 255, 0.1);
    border-radius: 8px;
    background: rgba(255, 255, 255, 0.05);
    color: #b5b5be;
    font-family: "Roboto", sans-serif;
    font-size: 11.5px;
    cursor: pointer;
    transition:
        background 0.15s ease,
        color 0.15s ease,
        border-color 0.15s ease;
}

.btn-copy:hover {
    background: rgba(255, 255, 255, 0.1);
    color: #f4f4f8;
    border-color: rgba(255, 255, 255, 0.2);
}

.btn {
    flex: 1;
    padding: 10px 0;
    border: none;
    border-radius: 12px;
    font-family: "Roboto", sans-serif;
    font-size: 14px;
    font-weight: 600;
    letter-spacing: 0.2px;
    cursor: pointer;
    transition:
        transform 0.1s ease,
        background 0.2s ease;
}

.btn:active {
    transform: scale(0.97);
}

.btn-cancel {
    background: rgba(255, 255, 255, 0.08);
    color: #cfcfd4;
}

.btn-cancel:hover {
    background: rgba(255, 255, 255, 0.14);
}

.btn-confirm {
    background: linear-gradient(180deg, #1d7a38 0%, #145c28 100%);
    color: #d9ffe4;
    box-shadow: 0 4px 16px rgba(35, 164, 70, 0.35);
}

.btn-confirm:hover {
    background: linear-gradient(180deg, #239347 0%, #1a6e32 100%);
}

.popup-enter-active,
.popup-leave-active {
    transition: opacity 0.22s ease;
}

.popup-enter-from,
.popup-leave-to {
    opacity: 0;
}

.popup-enter-active .popup-box,
.popup-leave-active .popup-box {
    transition: transform 0.22s ease;
}

.popup-enter-from .popup-box,
.popup-leave-to .popup-box {
    transform: translateY(18px);
}
</style>
