import type { Status } from "./types";

export interface InitialWindowState {
    restored: boolean;
    status: Status;
    connectedSinceMs: number | null;
    connectedUsers: number | null;
    appVersion: string | null;
    availableUpdate: string | null;
    updateDismissed: boolean;
}

declare global {
    interface Window {
        __TALKU_INITIAL_STATE__?: Partial<InitialWindowState>;
    }
}

const raw = window.__TALKU_INITIAL_STATE__;

export const initialWindowState: Readonly<InitialWindowState> = {
    restored: raw?.restored === true,
    status:
        raw?.status === "connected" ||
        raw?.status === "connecting" ||
        raw?.status === "disconnected"
            ? raw.status
            : "disconnected",
    connectedSinceMs:
        typeof raw?.connectedSinceMs === "number" ? raw.connectedSinceMs : null,
    connectedUsers:
        typeof raw?.connectedUsers === "number" ? raw.connectedUsers : null,
    appVersion: typeof raw?.appVersion === "string" ? raw.appVersion : null,
    availableUpdate:
        typeof raw?.availableUpdate === "string" ? raw.availableUpdate : null,
    updateDismissed: raw?.updateDismissed === true,
};
