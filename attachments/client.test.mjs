import assert from 'node:assert/strict';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';

const lib = pathToFileURL(process.cwd() + '/web/selkies-web-core/lib/');
const { createClipboardGestures, createLocalClipboardSender } = await import(new URL('clipboard-sync.ts', lib));
const { createFileDialogs } = await import(new URL('file-dialogs.ts', lib));
const { dropFiles } = await import(new URL('wechat.ts', lib));
const listeners = new Map();
const sent = [], notices = [], answers = [], uploads = [];
const input = {
    displayId: 'primary',
    send: key => sent.push(key),
    resetKeyboard() {},
    _isStreamLocked: () => false,
    _calculateTouchCoordinates: ev => sent.push([ev.clientX, ev.clientY]),
    _sendMouseState() {},
};
globalThis.window = {
    webrtcInput: input,
    addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, new Set());
        listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) { listeners.get(type)?.delete(fn); },
    postMessage(message) { notices.push(message); },
    dispatchEvent(event) { sent.push(event.type); },
    location: new URL('https://example.org/session/'),
};
globalThis.location = window.location;
globalThis.document = { hasFocus: () => true, activeElement: null };
globalThis.KeyboardEvent = class { constructor(type) { this.type = type; } };
globalThis.fetch = async (url, options) => {
    answers.push(JSON.parse(options.body));
    return { ok: true };
};
const dialogs = createFileDialogs({ canPrompt: () => true, uploader: {
    async uploadFileObject(file, name, route) {
        uploads.push([name, route]);
        if (file.name === 'fail.pdf') throw Error('rejected');
    }
}});
const gestures = createClipboardGestures({
    isChromium: true, canSync: () => true, canRead: () => true, binaryEnabled: () => true,
    getSendInFlight: () => null, readLocalClipboard: async () => sent.push('normal'),
});
gestures.wire();
function fire(type, data) {
    for (const listener of listeners.get(type)) {
        listener({ type, isTrusted: true, preventDefault() {}, stopImmediatePropagation() {}, ...data });
    }
}
const file = new File(['content'], 'Résumé.pdf');
const tick = () => new Promise(resolve => setTimeout(resolve, 5));
function paste(files) {
    fire('keydown', { key: 'v', ctrlKey: true });
    fire('paste', { clipboardData: { files } });
}
const id = 'a'.repeat(32);
function dialog(kind, token = id) {
    dialogs.receive({ event: 'ask', title: 'WeChat:' + kind, id: token, mode: 'open', multiple: true });
}
function reset() {
    for (const list of [sent, uploads, answers, notices]) list.length = 0;
}

test('paste waits for the matching clipboard receipt before forwarding Ctrl+V once', async () => {
    paste([file]);
    await tick();
    assert.deepEqual(sent, ['kd,65478', 'ku,65478']);
    dialog('paste');
    await tick();
    assert.deepEqual(uploads, [[file.name, 'https://example.org/session/api/file-dialog/' + id + '/upload']]);
    assert.deepEqual(answers[0], { action: 'open', paths: [file.name] });
    dialog('ready:' + 'c'.repeat(32), 'b'.repeat(32));
    assert.equal(sent.length, 2);
    dialog('ready:' + id, 'd'.repeat(32));
    dialog('ready:' + id, 'e'.repeat(32));
    assert.deepEqual(sent.slice(2), ['kd,65507', 'kd,118', 'ku,118', 'ku,65507']);
});

test('normal text and screenshots keep Chromium clipboard handling', async () => {
    for (const files of [[], [new File(['x'], 'image.png', {type: 'image/png'})]]) {
        reset();
        paste(files);
        await tick();
        assert.deepEqual(sent, ['normal', 'keydown']);
    }
});

test('drop maps stream coordinates first and never sends paste keys', async () => {
    reset();
    const event = { isTrusted: true, clientX: 33, clientY: 47, dataTransfer: {files: [file]} };
    assert.equal(dropFiles({ ...event, shiftKey: true }), false);
    assert.equal(dropFiles({ ...event, isTrusted: false }), false);
    input.isSharedMode = true;
    assert.equal(dropFiles(event), false);
    input.isSharedMode = false;
    assert.equal(dropFiles(event), true);
    dialog('drop');
    await tick();
    assert.deepEqual(sent, [[33, 47], 'kd,65477', 'ku,65477']);
    assert.deepEqual(answers[0].paths, [file.name]);
});

test('duplicate names, interrupted focus and failed batches cannot paste stale files', async () => {
    reset();
    paste([file, file]);
    await tick();
    assert.deepEqual(sent, []);
    paste([file, new File([''], 'fail.pdf')]);
    dialog('paste');
    await tick();
    assert.deepEqual(answers, [{action:'cancel'}]);
    paste([file]);
    dialog('paste');
    fire('pointerdown');
    await tick();
    assert.deepEqual(answers[1], {action:'cancel'});
    dialog('ready:' + id, 'f'.repeat(32));
    assert.equal(sent.includes('kd,118'), false);
    gestures.unwire();
});

test('F9 opens a multiple-file picker and cancellation is inert', async () => {
    reset();
    gestures.wire();
    let picker;
    document.createElement = () => (picker = { click() {} });
    fire('keydown', {key:'F9'});
    assert.equal(picker.multiple, true);
    assert.deepEqual(sent, []);
    picker.files = [file];
    picker.onchange();
    dialog('paste');
    await tick();
    assert.deepEqual(answers[0].paths, [file.name]);
    dialog('ready:' + id, 'b'.repeat(32));
    assert.deepEqual(sent.slice(-4), ['kd,65507','kd,118','ku,118','ku,65507']);
    gestures.unwire();
});

test('picker waits for window focus and blocks clipboard reads on both sides of change', async () => {
    reset();
    gestures.wire();
    let picker, focused = true, release;
    document.hasFocus = () => focused;
    document.createElement = () => (picker = { click() { focused = false; } });
    window.isSecureContext = true;
    Object.defineProperty(navigator, 'clipboard', {configurable:true, value:{
        readText: () => new Promise(resolve => { release = resolve; }),
    }});
    const sender = createLocalClipboardSender({
        isChromium: true, isSharedMode: () => false, canSync: () => true, canRead: () => true,
        binaryEnabled: () => false, sendClipboardData: async text => sent.push(text),
        clipboardSync: { localSig: async v => v, noteLocal: () => true, echoes: () => false },
    });
    const oldRead = sender.readAndSend();
    const oldRelease = release;
    navigator.clipboard.readText = async () => 'host clipboard';
    for (const earlyChange of [true, false]) {
        reset();
        fire('wechatPick');
        fire('blur');
        picker.files = [file];
        if (earlyChange) picker.onchange();
        assert.deepEqual(sent, []);
        focused = true;
        fire('focus');
        await sender.readAndSend();
        if (!earlyChange) picker.onchange();
        await tick();
        assert.deepEqual(sent, ['kd,65478', 'ku,65478']);
        dialog('paste');
        await tick();
        await sender.readAndSend();
        dialog('ready:' + id, 'b'.repeat(32));
        oldRelease('stale');
        await oldRead;
        assert.deepEqual(answers[0].paths, [file.name]);
        assert.deepEqual(sent, ['kd,65478','ku,65478','kd,65507','kd,118','ku,118','ku,65507']);
    }
    fire('wechatPick');
    picker.oncancel();
    focused = true;
    await sender.readAndSend();
    assert.equal(sent.at(-1), 'host clipboard');
    gestures.unwire();
    delete navigator.clipboard;
});
