import { copyFileSync, readFileSync, writeFileSync } from 'node:fs';

const lib = 'web/selkies-web-core/lib/';
copyFileSync(new URL('./wechat.ts', import.meta.url), lib + 'wechat.ts');

function edit(path, replacements) {
    let source = readFileSync(path, 'utf8');
    for (const [from, to] of replacements) {
        if (source.split(from).length !== 2) throw new Error('Selkies integration mismatch: ' + path + ' ' + from);
        source = source.replace(from, () => to);
    }
    writeFileSync(path, source);
}

edit(lib + 'file-upload.ts', [
    ['import { distinctNames, randomId }', "import { dropFiles } from './wechat.ts';\nimport { distinctNames, randomId }"],
    ['const dropped = droppedFiles(ev.dataTransfer!);', 'if (dropFiles(ev)) return;\n            const dropped = droppedFiles(ev.dataTransfer!);'],
]);

edit(lib + 'file-dialogs.ts', [
    ['import type { FileUploader }', "import { attachmentDialog, attachmentFailed, checkAttachment } from './wechat.ts';\nimport type { FileUploader }"],
    ['if (ready) toDashboards', 'if (attachmentDialog(request, answer)) return;\n                if (ready) toDashboards'],
    ['for (const request of asked.values()) toDashboards', "for (const request of asked.values()) if (!request.title.startsWith('WeChat:')) toDashboards"],
    ['for (const [i, file] of picked.entries()) {', `const attachment = request.title === 'WeChat:paste' || request.title === 'WeChat:drop';
                for (const [i, file] of picked.entries()) {
                    if (attachment) checkAttachment(id);`],
    ['const paths = request.directory', 'if (attachment) checkAttachment(id);\n                const paths = request.directory'],
    ['accepted.delete(id);\n            console.warn', 'attachmentFailed(id);\n            accepted.delete(id);\n            console.warn'],
]);

edit(lib + 'clipboard-sync.ts', [
    ['import type { ClipboardDecodeStream', "import { clipboardReadEpoch, pasteFiles, wireAttachments, unwireAttachments } from './wechat.ts';\nimport type { ClipboardDecodeStream"],
    ['async function readAndSend(): Promise<void> {', `async function readAndSend(): Promise<void> {
        const epoch = clipboardReadEpoch();
        if (epoch === null) return;`],
    ['if (turn < newestFound) return;', `if (clipboardReadEpoch() !== epoch) return;
                if (turn < newestFound) return;`],
    ['let pasteSeenAt = -Infinity;', 'let pasteSeenAt = -Infinity;\n    let filePaste = false;'],
    ['const awaitsPasteEvent = !reads && readsClipboard;', 'const awaitsPasteEvent = (!reads || binaryEnabled()) && readsClipboard;'],
    ['if (reads && readsClipboard && !ev.repeat && readLocalClipboard)', 'if (reads && readsClipboard && !binaryEnabled() && !ev.repeat && readLocalClipboard)'],
    ['if (reads) ev.preventDefault();', 'if (reads && !binaryEnabled()) ev.preventDefault();'],
    ['const holdStart = performance.now();', 'filePaste = false;\n            const holdStart = performance.now();'],
    ['const inflight = [];', `if (filePaste) { dropHeldPasteKeydowns(); return; }
                if (reads && awaitsPasteEvent && pasteSeenAt < holdStart && readLocalClipboard) {
                    pasteSeenAt = performance.now();
                    const read = readLocalClipboard().catch(() => {});
                    chordReadInFlight = read;
                    void read.then(() => { if (chordReadInFlight === read) chordReadInFlight = null; });
                }
                const inflight = [];`],
    ['if (chordReads()) return;', 'if (chordReads() && !binaryEnabled()) return;'],
    ['if (hasPendingServerWrite && hasPendingServerWrite()) return;\n        const cd', `if (binaryEnabled() && pasteFiles(event)) {
            filePaste = true;
            return;
        }
        if (chordReads()) {
            if (readLocalClipboard && binaryEnabled()) {
                const read = readLocalClipboard().catch(() => {});
                chordReadInFlight = read;
                void read.then(() => { if (chordReadInFlight === read) chordReadInFlight = null; });
            }
            return;
        }
        if (hasPendingServerWrite && hasPendingServerWrite()) return;
        const cd`],
    ["window.addEventListener('keydown', holdPasteWhileClipboardInFlight, true);", `wireAttachments(() => canSync() && canRead() && binaryEnabled(), getSendInFlight);
        window.addEventListener('keydown', holdPasteWhileClipboardInFlight, true);`],
    ["window.removeEventListener('keydown', holdPasteWhileClipboardInFlight, true);", `unwireAttachments();
        window.removeEventListener('keydown', holdPasteWhileClipboardInFlight, true);`],
]);

edit('web/selkies-dashboard/src/panels/catalog-bodies.tsx', [
    ['import { FileUp, FolderOpen }', 'import { FileUp, FolderOpen, Paperclip }'],
    ['<div className="files-actions">', `<div className="files-actions">
      {d.renderable.fileUpload && (
        <ActionButton title="Attach to WeChat (F9)" onClick={() => window.dispatchEvent(new Event("wechatPick"))}>
          <Paperclip /><Clip>Attach to WeChat</Clip>
        </ActionButton>
      )}`],
]);
