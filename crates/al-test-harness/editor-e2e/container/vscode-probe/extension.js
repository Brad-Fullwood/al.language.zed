// Opens AL_PROBE_FILE as the only tab, waits for the AL extension to check the
// project, then writes the active tab and the symbols to AL_PROBE_STATE every
// second. After `ready=1` it changes nothing, so a tab that comes to the front
// later is reported.
const vscode = require('vscode');
const fs = require('fs');

const file = process.env.AL_PROBE_FILE;
const state = process.env.AL_PROBE_STATE;
const MISSING_PACKAGE = 'AL1022';

const activeTab = () => vscode.window.tabGroups.activeTabGroup.activeTab;
const shownFile = () => activeTab()?.input?.uri?.fsPath;

async function openOnlyTheFile() {
  const others = vscode.window.tabGroups.all
    .flatMap((group) => group.tabs)
    .filter((tab) => tab.input?.uri?.fsPath !== file);
  if (others.length) await vscode.window.tabGroups.close(others);
  if (shownFile() !== file) await vscode.window.showTextDocument(vscode.Uri.file(file), { preview: false });
}

// The AL extension publishes diagnostics for app.json once it has read the packages.
async function symbols() {
  const manifest = vscode.languages.getDiagnostics().find(([uri]) => uri.path.endsWith('/app.json'));
  if (!manifest) return undefined;
  const missing = manifest[1]
    .filter((d) => (d.code?.value ?? d.code) === MISSING_PACKAGE)
    .map((d) => /name '([^']*)'/.exec(d.message)?.[1] ?? d.message);
  if (missing.length) return `missing ${missing.join(', ')}`;
  // `Company` is a table of the platform package. Symbols from a package have this scheme.
  const found = await vscode.commands.executeCommand('vscode.executeWorkspaceSymbolProvider', 'Company');
  return (found ?? []).some((symbol) => symbol.location.uri.scheme === 'al-preview')
    ? 'loaded'
    : 'no symbol of a package found';
}

exports.activate = () => {
  let ready = false;
  let busy = false;
  setInterval(async () => {
    if (busy) return;
    busy = true;
    try {
      if (!ready) await openOnlyTheFile();
      const loaded = await symbols();
      ready ||= loaded !== undefined && shownFile() === file;
      const active = shownFile() ?? `tab ${activeTab()?.label ?? 'none'}`;
      fs.writeFileSync(
        `${state}.new`,
        `ready=${ready ? 1 : 0}\nactive_file=${active}\nsymbols=${loaded ?? 'the AL extension did not check the project'}\n`,
      );
      fs.renameSync(`${state}.new`, state);
    } catch (error) {
      console.error('probe', error);
    } finally {
      busy = false;
    }
  }, 1000);
};
