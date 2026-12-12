import type { Input } from './input.ts';
import type { FileDialogRequest } from './file-dialogs.ts';

type Transfer = {
    kind: 'paste' | 'drop';
    files: File[];
    input: Input;
    id?: string;
    timer?: ReturnType<typeof setTimeout>;
};

let active: Transfer | undefined;
let lastDrop: string | undefined;
let clipboardAllowed = () => false;
let currentSend: () => Promise<void> | null = () => null;
let pickerEpoch = 0;
let pendingPicker: { input: Input; files?: File[] } | undefined;
let focusTimer: ReturnType<typeof setTimeout> | undefined;

export function clipboardReadEpoch() {
    return pendingPicker || active?.kind === 'paste' ? null : pickerEpoch;
}

function releasePicker() {
    clearTimeout(focusTimer);
    pendingPicker = undefined;
}

async function resumePicker() {
    const task = pendingPicker;
    if (!task?.files || !document.hasFocus()) return;
    const sending = currentSend();
    if (sending) await sending;
    if (pendingPicker !== task || !document.hasFocus()) return;
    releasePicker();
    if (task.input === controller()) begin(task.files);
}

function notice(message: string) {
    window.postMessage({ type: 'fileUpload', payload: {
        status: 'warning', fileName: 'WeChat', message,
    } }, window.location.origin);
}

function controller() {
    const input = window.webrtcInput;
    return input && !input.isSharedMode && input.displayId === 'primary' ? input : null;
}

function finish(message?: string) {
    clearTimeout(active?.timer);
    active = undefined;
    if (message) notice(message);
}

function cancel(event: Event) {
    if (!event.isTrusted) return;
    if (event.type !== 'blur') releasePicker();
    if (!active) return;
    finish('Attachment cancelled because focus or input changed.');
}

function begin(files: File[], drop?: DragEvent) {
    const input = controller();
    if (!input || !files.length) return;
    if (active) return notice('An attachment is already in progress.');
    if (!drop && !clipboardAllowed()) return notice('Enable incoming binary clipboard sync to attach files.');
    if (files.length > 64 || new Set(files.map(f => f.name)).size !== files.length ||
        files.some(f => !f.name || /[\\/\x00-\x1f\x7f-\x9f]/.test(f.name) || ['.', '..'].includes(f.name))) {
        return notice('Choose up to 64 files with distinct, valid names.');
    }
    if (drop && (input._isStreamLocked() || input.buttonMask)) {
        return notice('Release pointer lock and mouse buttons before dropping files.');
    }
    active = { files, input, kind: drop ? 'drop' : 'paste',
        timer: setTimeout(() => finish('WeChat did not open the attachment. Focus the chat and try again.'), 5000) };
    input.resetKeyboard();
    if (drop) {
        input._calculateTouchCoordinates(drop);
        input._sendMouseState();
    }
    const key = drop ? 0xffc5 : 0xffc6;
    input.send('kd,' + key);
    input.send('ku,' + key);
}

function pick() {
    const input = controller();
    if (!input || active || navigator.userActivation?.isActive === false) return;
    releasePicker();
    pickerEpoch++;
    const picker = document.createElement('input');
    picker.type = 'file';
    picker.multiple = true;
    const task: NonNullable<typeof pendingPicker> = { input };
    pendingPicker = task;
    picker.oncancel = () => { if (pendingPicker === task) releasePicker(); };
    picker.onchange = () => {
        if (pendingPicker !== task) return;
        task.files = Array.from(picker.files ?? []);
        focusTimer = setTimeout(() => {
            releasePicker();
            notice('Focus the chat and choose the files again.');
        }, 5000);
        void resumePicker();
    };
    picker.click();
}

function keydown(event: KeyboardEvent) {
    if (event.isTrusted && event.key === 'F9' && controller()) {
        event.preventDefault();
        event.stopImmediatePropagation();
        if (!event.repeat) pick();
    } else if (!event.repeat) cancel(event);
}

export function wireAttachments(enabled: () => boolean, sending: () => Promise<void> | null) {
    currentSend = sending;
    window.addEventListener('focus', resumePicker);
    clipboardAllowed = enabled;
    window.addEventListener('wechatPick', pick);
    window.addEventListener('keydown', keydown, true);
    window.addEventListener('blur', cancel);
    window.addEventListener('pointerdown', cancel, true);
}

export function unwireAttachments() {
    releasePicker();
    currentSend = () => null;
    window.removeEventListener('focus', resumePicker);
    finish();
    clipboardAllowed = () => false;
    window.removeEventListener('wechatPick', pick);
    window.removeEventListener('keydown', keydown, true);
    window.removeEventListener('blur', cancel);
    window.removeEventListener('pointerdown', cancel, true);
}

export function pasteFiles(event: ClipboardEvent) {
    const files = Array.from(event.clipboardData?.files ?? []);
    if (!event.isTrusted || !files.length || !controller()) return false;
    if (files.length === 1 && files[0].type.startsWith('image/')) return false;
    event.stopImmediatePropagation();
    begin(files);
    return true;
}

export function dropFiles(event: DragEvent) {
    const data = event.dataTransfer;
    if (!event.isTrusted || !controller() || !data?.files.length || event.shiftKey ||
        Array.from(data.items ?? []).some(item => item.webkitGetAsEntry?.()?.isDirectory)) return false;
    begin(Array.from(data.files), event);
    return true;
}

type Answer = (reply: { id: string; action: 'cancel' | 'open'; files?: File[] }) => Promise<void>;

export function attachmentDialog(request: FileDialogRequest, answer: Answer) {
    const { title, id } = request;
    if (request.mode !== 'open') return false;
    const ack = /^WeChat:(ready|error):([0-9a-f]{32})$/.exec(title);
    if (ack) {
        void answer({ id, action: 'cancel' });
        if (ack[2] === lastDrop && ack[1] === 'error') {
            notice('WeChat declined the drop. Try pasting into the chat.');
            lastDrop = undefined;
        }
        if (active?.id !== ack[2]) return true;
        const { input, kind } = active;
        if (ack[1] === 'error') finish('WeChat could not accept the attachment.');
        else if (kind === 'paste') {
            if (controller() !== input || !document.hasFocus() || !clipboardAllowed()) {
                finish('Focus the chat and paste again.');
            } else {
                finish();
                for (const key of ['kd,65507', 'kd,118', 'ku,118', 'ku,65507']) input.send(key);
            }
        }
        return true;
    }
    if (title !== 'WeChat:paste' && title !== 'WeChat:drop') return false;
    const task = active;
    if (!task || task.id || task.input !== controller() || title !== 'WeChat:' + task.kind ||
        !request.multiple || request.directory) return true;
    clearTimeout(task.timer);
    task.id = id;
    task.timer = setTimeout(() => finish('Attachment timed out.'), 900000);
    void answer({ id, action: 'open', files: task.files }).then(() => {
        if (task !== active) return;
        clearTimeout(task.timer);
        if (task.kind === 'drop') {
            lastDrop = id;
            finish();
        } else task.timer = setTimeout(() => finish('WeChat did not confirm clipboard readiness.'), 5000);
    });
    return true;
}

export function checkAttachment(id: string) {
    if (active?.id !== id || active.input !== controller() ||
        (active.kind === 'paste' && (!clipboardAllowed() || !document.hasFocus()))) {
        throw new Error('Attachment cancelled');
    }
}

export function attachmentFailed(id: string) {
    if (active?.id === id) finish('Attachment failed. Check that uploads are enabled.');
}
