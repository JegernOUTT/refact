/* eslint-disable @typescript-eslint/naming-convention */
import * as vscode from "vscode";
import * as chatTab from './chatTab';
import * as statisticTab from './statisticTab';
import * as usabilityHints from "./usabilityHints";
import * as path from 'path';
import { basename } from "path";
import {
    createCurrentProjectInfo,
    type CurrentProjectInfoPayload,
    resolveFilePathWithinWorkspace,
} from "./sidebarPaths";
import { v4 as uuidv4 } from "uuid";
import {
    type ChatMessages,
    isOpenExternalUrl,
    updateConfig,
    type FileInfo,
    setFileInfo,
    type Snippet,
    setSelectedSnippet,
    type InitialState,
    newChatAction,
    ideOpenHotKeys,
    ideOpenFile,
    ideNewFileAction,
    ideOpenSettingsAction,
    ideDiffPasteBackAction,
    type ChatThread,
    ideAnimateFileStart,
    ideAnimateFileStop,
    ideChatPageChange,
    ideEscapeKeyPressed,
    ideIsChatStreaming,
    ideIsChatReady,
    setCurrentProjectInfo,
    ideToolCall,
    ToolEditResult,
    ideToolCallResponse,
    ideAttachFileToChat,
    TextDocToolCall,
    ideSetLoginMessage,
    OpenFilePayload,
    ideTaskDone,
    ideAskQuestions,
    sanitizeEngineBaseUrl,
    ideSwitchToThread
} from "refact-chat-js/dist/events";
import { diff_paste_back } from "./chatTab";
import { execFile } from "child_process";
import * as estate from './estate';
import { animation_start } from "./interactiveDiff";
import {
    REFACT_DIFF_SCHEME,
    buildRefactDiffBeforeUri,
    closeRefactDiffTabsForUri,
    disposeRefactDiffBeforeUri,
} from "./nativeDiff";
import { backendConfigForStatus, effectiveLspPortForStatus, type RefactBackendConfig } from "./backendStatus";
import { webviewEndpointConfig } from "./sidebarConfig";
import { getIdeLogSnapshot } from "./ideLogBuffer";
import { HostDecisionNotifications } from "./hostDecisions";
import { emptyRuntimeVersions, type RuntimeVersions } from "./runtimeVersions";
import { BUS_CANCEL_OPEN_MESSAGE, BUS_CONTROL_MESSAGE, BUS_DISPOSE_MESSAGE, BUS_FRAME_MESSAGE, BUS_OPENED_MESSAGE, BUS_ATTACHMENT_MESSAGE, BUS_READY_MESSAGE, isBusRequest, type ViewRelay } from "./eventBus/relay";

const OPEN_CHAT_IN_BROWSER_EVENT = "ide/openChatInBrowser";

type FeatureConfig = NonNullable<Parameters<typeof updateConfig>[0]["features"]> & { codegraph?: boolean };
type ConfigUpdatePayload = Omit<Parameters<typeof updateConfig>[0], "features"> & { features?: FeatureConfig } & RefactBackendConfig & { lspUrl?: string; daemonPort?: number; runtimeVersions?: RuntimeVersions };
type InitialConfig = Omit<InitialState["config"], "features"> & { features?: FeatureConfig; runtimeVersions?: RuntimeVersions };

type QueuedWebviewMessage = {
    generation: number;
    message: unknown;
    durable: boolean;
};

type ToolEditRef = { chatId: string; toolCallId?: string };

export async function open_chat_tab(
    question: string,
    editor: vscode.TextEditor | undefined,
    attach_default: boolean,   // checkbox set on start, means attach the current file
    model: string,
    messages: ChatMessages,
    chat_id: string,
    append_snippet_to_input: boolean = false,
): Promise<chatTab.ChatTab|undefined> {
    if (global.side_panel?.chat) {
        global.side_panel.chat = null;
    }

    if (global.side_panel && global.side_panel._view) {
        const chat: ChatThread =  {
            id: uuidv4(),
            messages: question ? [
                ...messages,
                {role: "user", content: question},
            ] : [],
            model: model,
            new_chat_suggested: {
                wasSuggested: false,
            }
        };
        global.side_panel.goto_chat(chat);  // changes html

    }
    return;
}

export class PanelWebview implements vscode.WebviewViewProvider {
    _view?: vscode.WebviewView;
    _history: string[] = [];
    selected_lines_count: number = 0;
    access_level: number = -1;
    cancel_token: vscode.CancellationToken | undefined = undefined;
    public address: string;

    public chat: chatTab.ChatTab | null = null;
    public statistic: statisticTab.StatisticTab | null = null;
    public tool_edit_in_progress: null | {chatId: string, toolCallId?: string} = null;
    private readonly decisionNotifications = new HostDecisionNotifications({
        badge: count => this.updateBadge(count),
        notify: message => vscode.window.showInformationMessage(message, "Open Chat"),
        openChat: chatId => this.switchToChat(chatId),
    });
    private busRelay?: ViewRelay;
    private busViewGeneration?: number;
    private chatReadyGeneration: number = 0;
    private isChatReady: boolean = false;
    private queuedWebviewMessages: QueuedWebviewMessage[] = [];
    // public chatHistoryProvider: ChatHistoryProvider|undefined;

    _disposables: vscode.Disposable[] = [];

    public static readonly viewType = "refactai-toolbox";

    constructor(public readonly context: vscode.ExtensionContext) {
        // this.chatHistoryProvider = undefined;
        this.address = "";
        this.js2ts_message = this.js2ts_message.bind(this);

        this.handleEvents = this.handleEvents.bind(this);

        this._disposables.push(vscode.window.onDidChangeActiveTextEditor(() => {
            this.postActiveFileInfo();
            this.sendSnippetToChat();
          }));

        this._disposables.push(vscode.window.onDidChangeTextEditorSelection(() => {
           this.postActiveFileInfo();
           this.sendSnippetToChat();
        }));

        this._disposables.push(vscode.workspace.onDidChangeConfiguration(event => {
            if(
                event.affectsConfiguration("refactai.ast") ||
                event.affectsConfiguration("refactai.codegraph") ||
                event.affectsConfiguration("refactai.submitChatWithShiftEnter") ||
                event.affectsConfiguration("refactai.xperimental") ||
                event.affectsConfiguration("refactai.daemonPort") ||
                event.affectsConfiguration("refactai.browserHost")
            ) {
                this.handleSettingsChange();
            }
        }));

        this._disposables.push(vscode.workspace.onDidChangeWorkspaceFolders(() => {
            global.rust_binary_blob?.workspace_folders_changed();
            this.sendCurrentProjectInfo();
            this.handleSettingsChange();
        }));


        // this._disposables.push(vscode.workspace.onDidOpenTextDocument((event) => {
        //     console.log("onDidOpenTextDocument");
        //     console.log(event);
        // }));

        // this._disposables.push(vscode.workspace.onDidCloseTextDocument((event) => {
        //     console.log("onDidCloseTextDocument");
        //     console.log(event);
        // }));
        // // workspace onDidOpenTextDocument and onDidCloseTextDocument:

        // TODO: theme changes.
    }

    private nextWebviewGeneration() {
        const nextGeneration = this.chatReadyGeneration + 1;
        this.chatReadyGeneration = nextGeneration;
        this.isChatReady = false;
        this.queuedWebviewMessages = this.queuedWebviewMessages
            .filter(item => item.generation === 0 || item.durable)
            .map(item => ({ ...item, generation: nextGeneration }));
        this.clearBusRelay();
        return nextGeneration;
    }

    private clearBusRelay() {
        this.busRelay?.dispose();
        this.busRelay = undefined;
        this.busViewGeneration = undefined;
    }

    private async renderWebview(view: vscode.WebviewView, chatThread?: ChatThread) {
        const generation = this.nextWebviewGeneration();
        const html = await this.html_main_screen(view.webview, generation, chatThread);
        if (view !== this._view || generation !== this.chatReadyGeneration) { return; }
        const blob = global.rust_binary_blob;
        this.busViewGeneration = generation;
        this.busRelay = blob?.open_bus_view(message => view.webview.postMessage({ ...message, viewGeneration: generation }));
        view.webview.html = html;
    }

    private async flushQueuedWebviewMessages() {
        if (!this._view || !this.isChatReady) {
            return;
        }
        const generation = this.chatReadyGeneration;
        const readyMessages = this.queuedWebviewMessages.filter(item => item.generation === generation);
        this.queuedWebviewMessages = this.queuedWebviewMessages.filter(item => item.generation !== generation);
        for (const item of readyMessages) {
            if (!this._view || !this.isChatReady || this.chatReadyGeneration !== generation) {
                this.queuedWebviewMessages.unshift(item);
                continue;
            }
            try {
                const delivered = await this._view.webview.postMessage(item.message);
                if (!delivered && item.durable) {
                    this.queuedWebviewMessages.unshift(item);
                }
            } catch (error) {
                console.warn("Failed to post queued message to chat webview", error);
                if (item.durable) {
                    this.queuedWebviewMessages.unshift(item);
                }
            }
        }
    }

    private isDurableWebviewMessage(message: unknown): boolean {
        if (!message || typeof message !== "object" || !("type" in message)) {
            return false;
        }
        const type = (message as { type?: unknown }).type;
        return type === updateConfig.type ||
            type === setFileInfo.type ||
            type === setSelectedSnippet.type ||
            type === setCurrentProjectInfo.type;
    }

    public postMessageToChat(message: unknown, requireReady: boolean = true, durable: boolean = this.isDurableWebviewMessage(message)) {
        if (!this._view) {
            this.queuedWebviewMessages.push({ generation: 0, message, durable });
            return;
        }
        if (!requireReady || this.isChatReady) {
            this._view.webview.postMessage(message).then((delivered) => {
                if (!delivered && durable) {
                    this.queuedWebviewMessages.push({ generation: this.chatReadyGeneration, message, durable });
                }
            }, (error) => {
                console.warn("Failed to post message to chat webview", error);
                if (durable) {
                    this.queuedWebviewMessages.push({ generation: this.chatReadyGeneration, message, durable });
                }
            });
            return;
        }
        this.queuedWebviewMessages.push({ generation: this.chatReadyGeneration, message, durable });
    }

    // handleEvents(data: any) {
    //     if(!this._view) { return; }
    //     return composeHandlers(this.chat?.handleEvents, this.js2ts_message)(data);
    // }

    getOpenFiles(): string[] {
        const openDocuments = vscode.workspace.textDocuments.filter(doc => !doc.isClosed);
        const openFiles = openDocuments.map(document => document.uri.fsPath);
        return openFiles;
    }

    sendSnippetToChat() {
        const snippet = this.getSnippetFromEditor();
        if(!snippet) { return; }
        const message = setSelectedSnippet(snippet);
        this.postMessageToChat(message);
    }

    trimIndent(code: string) {
        if(/^\s/.test(code) === false) { return code; }
        const lastLine = code.split("\n").slice(-1)[0];
        if(/^\s/.test(lastLine) === false) { return code; }
        const tabSettings = vscode.workspace.getConfiguration("editor").get<number>("tabSize") ?? 4;
        const spaces = " ".repeat(tabSettings);
        const spacedCode = code.replace(/^\t+/gm, (match) => {
            return match.replace(/\t/g, spaces);
        });
        const regexp = new RegExp(`^${spaces}`, "gm");
        const indented = spacedCode.replace(regexp, "");
        return indented;
    }

    getSnippetFromEditor(): Snippet {
        // if(!this.working_on_snippet_code) { return; }
        const language = vscode.window.activeTextEditor?.document.languageId ?? "";
        const isEmpty = vscode.window.activeTextEditor?.selection.isEmpty ?? true;
        const selection = vscode.window.activeTextEditor?.selection;
        const code = isEmpty ? "" : vscode.window.activeTextEditor?.document.getText(selection) ?? "";
        const filePath = vscode.window.activeTextEditor?.document.fileName?? "";
        const fileName = basename(filePath);


        return {
            code: code,
            language,
            path: filePath,
            basename: fileName
        };
    }

    postActiveFileInfo() {
        const file = this.getActiveFileInfo();
        if(file === null) {
            const message = setFileInfo({  name: "",
                line1: null,
                line2: null,
                can_paste: false,
                path: "",
                cursor: null
            });
            this.postMessageToChat(message);
        } else {
            const message = setFileInfo(file);
            this.postMessageToChat(message);
        }
    }

    getActiveFileInfo(): FileInfo | null {
        if(vscode.window.activeTextEditor?.document.uri.scheme !== "file" && vscode.window.activeTextEditor?.document.uri.scheme!== "vscode-userdata") {
            return null;
        }
        const file_path =
			vscode.window.activeTextEditor?.document.fileName || "";
        const file_name = basename(file_path);
        const file_content = vscode.window.activeTextEditor?.document.getText() || "";
        const start = vscode.window.activeTextEditor?.selection.start;
        const end = vscode.window.activeTextEditor?.selection.end;
        const lineCount = vscode.window.activeTextEditor?.document.lineCount ?? 0;
        const cursor = vscode.window.activeTextEditor?.selection.active.line ?? null;
        const can_paste = vscode.window.activeTextEditor?.document.uri.scheme === "file";

        const maybeLineInfo = start !== undefined && end !== undefined && !start.isEqual(end)
            ? { line1: start.line + 1, line2: end.line + 1 }
            : { line1:  1, line2: lineCount + 1 };

        const file = {
            name: file_name,
            content: file_content,
            path: file_path,
            usefulness: 100,
            cursor,
            can_paste,
            ...maybeLineInfo,
        };

        return file;
    }

    getActiveWorkspace(): string | undefined {
        const activeEditor = vscode.window.activeTextEditor;
        if (activeEditor) {
            const workspaceFolder = vscode.workspace.getWorkspaceFolder(activeEditor.document.uri);
            return workspaceFolder?.name;
        } else {
            const workspaceFolders = vscode.workspace.workspaceFolders;
            if (workspaceFolders?.length === 1) {
                return workspaceFolders[0].name;
            }
        }
    }

    private getWorkspaceRoots(): string[] {
        return (vscode.workspace.workspaceFolders ?? [])
            .filter(folder => folder.uri.scheme === "file")
            .map(folder => path.resolve(folder.uri.fsPath));
    }

    private getCurrentProjectInfo(): CurrentProjectInfoPayload {
        return createCurrentProjectInfo(vscode.workspace.name ?? "", this.getWorkspaceRoots());
    }

    private runtimeVersionsConfig(): RuntimeVersions {
        return global.rust_binary_blob?.runtime_versions?.() ?? emptyRuntimeVersions(vscode.extensions.getExtension("smallcloud.codify")?.packageJSON?.version);
    }

    private backendConfig(): RefactBackendConfig {
        return backendConfigForStatus(
            global.rust_binary_blob?.backend_status?.() ?? "connecting",
            global.rust_binary_blob?.connection_issue?.() ?? null,
        );
    }

    private backendLspPort(rawPort: number | undefined): number {
        return effectiveLspPortForStatus(rawPort ?? 0, global.rust_binary_blob?.backend_status?.() ?? "connecting");
    }

    handleSettingsChange() {
        this.bindDecisionScope();

        const ast =
            vscode.workspace
                .getConfiguration()
                ?.get<boolean>("refactai.ast") ?? false;

        const codegraph =
            vscode.workspace
                .getConfiguration()
                ?.get<boolean>("refactai.codegraph") ?? false;


        const rawPort = global.rust_binary_blob?.get_port();
        const port = this.backendLspPort(rawPort);
        const submitChatWithShiftEnter = vscode.workspace.getConfiguration()?.get<boolean>("refactai.submitChatWithShiftEnter")?? false;

        const currentActiveWorkspaceName = this.getActiveWorkspace();

        const backendConfig = this.backendConfig();
        const config: ConfigUpdatePayload = {
            runtimeVersions: this.runtimeVersionsConfig(),
            daemonPort: global.rust_binary_blob?.daemon_control_port?.(),
            lspPort: port,
            shiftEnterToSubmit: submitChatWithShiftEnter,
            features: {ast, codegraph},
            currentWorkspaceName: currentActiveWorkspaceName,
            ...webviewEndpointConfig(
                backendConfig.backendReady,
                global.rust_binary_blob?.rust_url?.() || undefined,
                global.rust_binary_blob?.browser_url?.() || undefined,
            ),
            ...backendConfig,
        };
        const message = updateConfig(config);

        this.postMessageToChat(message);
    }

    public attachFile(path: string) {
        const action = ideAttachFileToChat(path);
        this.postMessageToChat(action);
    }


    public new_statistic(view: vscode.WebviewView)
    {
        this.statistic = new statisticTab.StatisticTab(view);
        return this.statistic;
    }

    public resolveWebviewView(
        webviewView: vscode.WebviewView,
        context: vscode.WebviewViewResolveContext,
        cancel_token: vscode.CancellationToken
    ) {
        this._view = webviewView;
        this.cancel_token = cancel_token;
        this.bindDecisionScope();
        this.decisionNotifications.reconnect();

        webviewView.webview.options = {
            enableScripts: true,
            localResourceRoots: [this.context.extensionUri],
        };
        webviewView.onDidChangeVisibility(() => {
            // do nothing
        });

        vscode.commands.registerCommand('workbench.action.focusSideBar', () => {
            webviewView.webview.postMessage({ command: "focus" });
        });

        webviewView.webview.onDidReceiveMessage(async (data) => {
            if (this._view !== webviewView) { return; }
            if (isBusRequest(data?.type)) {
                if (data.viewGeneration === this.busViewGeneration) { this.busRelay?.handleMessage(data); }
                return;
            }
            this.handleEvents(data);
        });
        webviewView.onDidDispose(() => {
            if (this._view === webviewView) {
                this._view = undefined;
                this.clearBusRelay();
                this.decisionNotifications.reconnect();
            }
        });
        void this.goto_main();
    }

    public async goto_main()
    {
        this.address = "";
        if (!this._view) {
            return;
        }
        await this.renderWebview(this._view);
    }

    // can change this to
    public async goto_chat(chat_thread?: ChatThread)
    {
        // this.html_main_screen(this._view.webview);
        // this.address = chat.chat_id;
        if (!this._view) {
            return;
        }
        await this.renderWebview(this._view, chat_thread);
    }

    public async newChat()
    {
        const message = newChatAction();
        this.postMessageToChat(message);
    }

    public async js2ts_message(data: any)
    {
        if (!this._view) {
            return;
        }
        // console.log(`RECEIVED JS2TS: ${JSON.stringify(data)}`);
        switch (data.type) {
        // case EVENT_NAMES_FROM_CHAT.OPEN_IN_CHAT_IN_TAB:
        // case "open_chat_in_new_tab": {
        //     const chat_id = data?.chat_id || this.chat?.chat_id;
        //     // const chat_id = data.payload.id;
        //     if(!chat_id || typeof chat_id !== "string") {return; }
        //     if(!this.chatHistoryProvider) { return; }

        //     const openTab = global.open_chat_tabs?.find(tab => tab.chat_id === chat_id);
        //     if(openTab) {
        //         return openTab.focus();
        //     }
        //     // is extensionUri defined anywhere?
        //     await chatTab.ChatTab.open_chat_in_new_tab(this.chatHistoryProvider, chat_id, this.context.extensionUri.toString(), true);
        //     this.chat = null;
        //     return this.goto_main();
        // }

        // case "focus_back_to_editor": {
        //     vscode.commands.executeCommand('workbench.action.focusActiveEditorGroup');
        //     break;
        // }

        // case "delete_chat": {
        //     const chat_id = data.chat_id;
        //     await this.make_sure_have_chat_history_provider().delete_chat(chat_id);
        //     break;
        // }
        // case "button_hf_open_tokens": {
        //     vscode.env.openExternal(vscode.Uri.parse(`https://huggingface.co/settings/tokens`));
        //     break;
        // }
        // case "privacy": {
        //     vscode.commands.executeCommand("refactaicmd.privacySettings");
        //     break;
        // }
        case "openSettings": {
            vscode.commands.executeCommand("refactaicmd.openSettings");
            break;
        }
        // case "openKeys": {
        //     vscode.commands.executeCommand("workbench.action.openGlobalKeybindings", "Refact.ai");
        //     break;
        // }
        // case "restore_chat": {
        //     const chat_id = data.chat_id;
        //     if (!chat_id) {
        //         break;
        //     }
        //     let editor = vscode.window.activeTextEditor;

        //     const caps = await get_caps();

        //     let chat: OldChat | undefined = await this.make_sure_have_chat_history_provider().lookup_chat(chat_id);
        //     if (!chat) {
        //         console.log(`Chat ${chat_id} not found, cannot restore`);
        //         break;
        //     }

        //     const openTab = global.open_chat_tabs?.find(tab => tab.chat_id === chat_id);
        //     if(openTab) {
        //         return openTab.focus();
        //     } else {
        //         const model = caps.running_models.includes(chat.chatModel)
		// 			? chat.chatModel
		// 			: caps.code_chat_default_model;

        //         // await open_chat_tab(
        //         //     "",
        //         //     editor,
        //         //     true,
        //         //     model,
        //         //     chat.messages,
        //         //     chat_id,
        //         // );
        //     }
        //     break;
        // }
        // case EVENT_NAMES_FROM_CHAT.BACK_FROM_CHAT:
        // case EVENT_NAMES_FROM_STATISTIC.BACK_FROM_STATISTIC:
        // case "back-from-chat": {
        //     this.goto_main();
        //     this.chat = null;
        //     break;
        // }

        }
    }

    private async openChatInBrowser() {
        const url = global.rust_binary_blob?.browser_url?.() ?? "";
        if (!url) {
            vscode.window.showWarningMessage("Refact engine is not running yet.");
            return;
        }
        await vscode.env.openExternal(vscode.Uri.parse(url));
    }

    private async handleEvents(e: any) {
        if(!e || typeof e !== "object") {
            return;
        }
        if(!("type" in e)) {
            return;
        }
        if(e.type === "ide/requestLogs") {
            const requestedLimit = typeof e.payload?.limit === "number" && Number.isFinite(e.payload.limit) ? e.payload.limit : 400;
            const limit = Math.min(500, Math.max(1, Math.floor(requestedLimit)));
            return this._view?.webview.postMessage({ type: "ide/logLines", payload: { lines: getIdeLogSnapshot(limit) } });
        }
        console.log("sidebar event", e);
        if (isOpenExternalUrl(e)) {
            await vscode.env.openExternal(vscode.Uri.parse(e.payload.url));
        }

        if(e.type === OPEN_CHAT_IN_BROWSER_EVENT) {
            return this.openChatInBrowser();
        }

        if(ideNewFileAction.match(e)) {
            const action = e as ReturnType<typeof ideNewFileAction>;
            return vscode.workspace.openTextDocument().then((document) => {
                vscode.window.showTextDocument(document, vscode.ViewColumn.Active)
                    .then((editor) => {
                        editor.edit((editBuilder) => {
                            editBuilder.insert(new vscode.Position(0, 0), action.payload);
                        });
                    });
            });
        }

        if(ideOpenHotKeys.match(e)) {
            return vscode.commands.executeCommand("workbench.action.openGlobalKeybindings", "refact.ai");
        }

        if(ideOpenSettingsAction.match(e)) {
            return vscode.commands.executeCommand("workbench.action.openSettings", "refactai");
        }

        if(ideOpenFile.match(e)) {
            return this.handleOpenFile(e.payload);
        }

        if(ideDiffPasteBackAction.match(e)) {
            this.tool_edit_in_progress = e.payload.chatId ? {chatId: e.payload.chatId, toolCallId: e.payload.toolCallId} : null;
            return this.handleDiffPasteBack(e.payload.content);
        }


        if(ideAnimateFileStart.match(e)) {
            return this.startFileAnimation(e.payload);
        }

        if(ideAnimateFileStop.match(e)) {
            return this.stopFileAnimation(e.payload);
        }

        if(ideChatPageChange.match(e)) {
            return this.handleCurrentChatPage(e.payload);
        }

        if(ideIsChatStreaming.match(e)) {
            return this.handleStreamingChange(e.payload);
        }
        if(ideIsChatReady.match(e)) {
            return this.handleChatReady(e.payload);
        }

        if (ideSetLoginMessage.match(e)) {
            return this.handleSetLoginMessage(e.payload);
        }

        if(ideEscapeKeyPressed.match(e)) {
            return this.handleEscapePressed(e.payload);
        }

        if(ideToolCall.match(e)) {
            this.tool_edit_in_progress = {chatId: e.payload.chatId, toolCallId: e.payload.toolCall.id};
            return this.handleToolEdit(e.payload.toolCall, e.payload.edit);
        }

        if(ideTaskDone.match(e)) {
            return this.handleTaskDone(e.payload);
        }

        if(ideAskQuestions.match(e)) {
            return this.handleAskQuestions(e.payload);
        }
        if(e?.type === "ide/decisionResolved") {
            this.bindDecisionScope();
            return this.decisionNotifications.resolved(e.payload);
        }
        // if(ideOpenChatInNewTab.match(e)) {
        //     return this.handleOpenInTab(e.payload);
        // }
    }

    // async handleOpenInTab(chat_thread: ChatThread) {
    //     if(!this._view) {
    //         // Can this._view be undefined?
    //         return;
    //     }

    //     const panel = vscode.window.createWebviewPanel(
    //         "refact-chat-tab",
    //         truncate(`Refact.ai ${chat_thread.title}`, 24),
    //         vscode.ViewColumn.One,
    //         {
    //             enableScripts: true,
    //             retainContextWhenHidden: true,
    //         }
    //     );

    //     // make the global tabs an object with chat id as the key.
    //     const html = await this.html_main_screen(this._view.webview, chat_thread, true);
    //     global.open_chat_panels[chat_thread.id] = panel;
    //     panel.onDidDispose(() => {
    //         delete global.open_chat_panels[chat_thread.id];
    //     });
    //     this.goto_main();
    //     panel.webview.html = html;

    // }

    async handleToolEdit(toolCall: TextDocToolCall,  toolEdit: ToolEditResult) {
        const args = toolCall.function.arguments;
        const filePath = 'path' in args ? args.path : undefined;
        if (typeof filePath !== "string" || filePath.length === 0) {
            console.error('Tool call arguments missing path property');
            this.toolEditChange("", false);
            return;
        }

        if(!toolEdit.file_before && toolEdit.file_after) {
            return this.createNewFileWithContent(filePath, toolEdit.file_after);
        }

        const pending = this.tool_edit_in_progress;
        this.tool_edit_in_progress = null;
        return this.addDiffToFile(filePath, toolEdit.file_after, pending);
    }


    // This isn't called
    async deleteFile(fileName: string) {
        const uri = this.filePathToUri(fileName);
        if (!uri) {
            return;
        }
        const edit = new vscode.WorkspaceEdit();
        edit.deleteFile(uri);
        return vscode.workspace.applyEdit(edit).then(success => {
            if(!success) {
                vscode.window.showInformationMessage("Error: could not delete: "  + uri);
            }
        });
    }

    createNewFileWithContent(fileName: string, content: string) {
        const uri = this.filePathToUri(fileName);
        if (!uri) {
            this.toolEditChange(fileName, false);
            return;
        }
        const newFile = vscode.Uri.parse('untitled:' + uri.fsPath);
        vscode.workspace.openTextDocument(newFile).then(document => {
            const edit = new vscode.WorkspaceEdit();
            edit.insert(newFile, new vscode.Position(0, 0), content);
            return vscode.workspace.applyEdit(edit).then(success => {
                if (success) {
                    this.watchFileForSaveOrClose(document);
                    vscode.window.showTextDocument(document);
                    // TOOD: send message to ide when file is saved, or closed
                } else {
                    vscode.window.showInformationMessage('Error: creating file ' + fileName);
                }
            });
        });
    }

    watchFileForSaveOrClose(document: vscode.TextDocument) {
        const disposables: vscode.Disposable[] = [];
        const saveDisposable = vscode.workspace.onDidSaveTextDocument((savedDoc) => {
            if (savedDoc.uri.toString() === document.uri.toString()) {
                this.toolEditChange(document.uri.fsPath, true);
                disposables.forEach(d => d.dispose());
            }
        });
        disposables.push(saveDisposable);

        const closeDisposable = vscode.workspace.onDidCloseTextDocument((closedDoc) => {
            if (closedDoc.uri.toString() === document.uri.toString()) {
                // Send message to webview that file was closed
                this.toolEditChange(document.uri.fsPath, false);
                disposables.forEach(d => d.dispose());
            }
        });
        disposables.push(closeDisposable);

        this._disposables.push(...disposables);
    }

    toolEditChange(path: string, accepted: boolean | "indeterminate") {
        if(this.tool_edit_in_progress) {
            const action = ideToolCallResponse({
                chatId: this.tool_edit_in_progress.chatId,
                toolCallId: this.tool_edit_in_progress.toolCallId ?? "",
                accepted
            });
            this.postMessageToChat(action);
            this.tool_edit_in_progress = null;
        }
    }

    async addDiffToFile(fileName: string, content: string, pending: ToolEditRef | null) {
        const uri = this.filePathToUri(fileName);
        if (!uri) {
            this.sendToolEditDecision(pending, false);
            return;
        }
        const document = await vscode.workspace.openTextDocument(uri);

        const originalContent = document.getText();
        const fullRange = new vscode.Range(
            new vscode.Position(0, 0),
            new vscode.Position(document.lineCount, 0),
        );
        const stageEdit = new vscode.WorkspaceEdit();
        stageEdit.replace(uri, fullRange, content);
        const staged = await vscode.workspace.applyEdit(stageEdit);
        if (!staged) {
            this.sendToolEditDecision(pending, false);
            return;
        }

        const shortName = basename(fileName);
        const beforeUri = buildRefactDiffBeforeUri(shortName, originalContent);
        const title = `${shortName}: Original \u2194 Refact changes (save to apply)`;
        await vscode.commands.executeCommand(
            "vscode.diff",
            beforeUri,
            uri,
            title,
            { preview: false } as vscode.TextDocumentShowOptions,
        );

        this.watchNativeDiffDecision(uri, originalContent, beforeUri, pending);
    }

    private sendToolEditDecision(pending: ToolEditRef | null, accepted: boolean) {
        if (!pending) {
            return;
        }
        const action = ideToolCallResponse({
            chatId: pending.chatId,
            toolCallId: pending.toolCallId ?? "",
            accepted,
        });
        this.postMessageToChat(action);
    }

    private async revertStagedEdit(uri: vscode.Uri, originalContent: string) {
        const openDoc = vscode.workspace.textDocuments.find(
            (doc) => doc.uri.toString() === uri.toString(),
        );
        if (!openDoc || !openDoc.isDirty || openDoc.getText() === originalContent) {
            return;
        }
        const revertEdit = new vscode.WorkspaceEdit();
        const fullRange = new vscode.Range(
            new vscode.Position(0, 0),
            new vscode.Position(openDoc.lineCount, 0),
        );
        revertEdit.replace(uri, fullRange, originalContent);
        await vscode.workspace.applyEdit(revertEdit);
    }

    private watchNativeDiffDecision(
        uri: vscode.Uri,
        originalContent: string,
        beforeUri: vscode.Uri,
        pending: ToolEditRef | null,
    ) {
        let decided = false;
        const disposables: vscode.Disposable[] = [];
        const finish = (accepted: boolean) => {
            if (decided) {
                return;
            }
            decided = true;
            disposables.forEach((d) => d.dispose());
            this.sendToolEditDecision(pending, accepted);
            disposeRefactDiffBeforeUri(beforeUri);
        };

        const saveDisposable = vscode.workspace.onDidSaveTextDocument((savedDoc) => {
            if (savedDoc.uri.toString() === uri.toString()) {
                finish(true);
                void closeRefactDiffTabsForUri(uri);
            }
        });
        disposables.push(saveDisposable);

        const tabDisposable = vscode.window.tabGroups.onDidChangeTabs((event) => {
            if (decided) {
                return;
            }
            for (const tab of event.closed) {
                const input = tab.input;
                if (
                    input instanceof vscode.TabInputTextDiff &&
                    input.original.scheme === REFACT_DIFF_SCHEME &&
                    input.modified.fsPath === uri.fsPath
                ) {
                    void this.revertStagedEdit(uri, originalContent).then(() => finish(false));
                    return;
                }
            }
        });
        disposables.push(tabDisposable);

        this._disposables.push(...disposables);
    }

    // this isn't called
    async editFileWithContent(fileName: string, content: string) {
        const uri = this.filePathToUri(fileName);
        if (!uri) {
            return;
        }
        const document = await vscode.workspace.openTextDocument(uri);

        const start = new vscode.Position(0, 0);
        const end = new vscode.Position(document.lineCount, 0);
        const range = new vscode.Range(start, end);

        const edit = new vscode.WorkspaceEdit();
        edit.delete(document.uri, range);
        edit.insert(document.uri, start, content);
        vscode.workspace.applyEdit(edit).then(success => {
            if(success) {
                vscode.window.showTextDocument(document);
            } else {
                vscode.window.showInformationMessage('Error: editing file ' + fileName);
            }
        });
    }


    async handleCurrentChatPage(page: string) {
        this.context.globalState.update("chat_page", JSON.stringify(page));
        vscode.commands.executeCommand("setContext", "refactai.chat_page", page);
    }

    async handleStreamingChange(state: boolean) {
        global.is_chat_streaming = state;
    }

    handleChatReady(state: boolean) {
        this.isChatReady = state;
        if (!state) {
            return;
        }
        this.flushQueuedWebviewMessages();
        this.handleSettingsChange();
        this.sendCurrentProjectInfo();
        this.postActiveFileInfo();
        this.sendSnippetToChat();
    }


    handleSetLoginMessage(message: string) {
        usabilityHints.show_message_from_server('InferenceServer', message);
    }

    async handleEscapePressed(mode: string) {
        const editor = vscode.window.activeTextEditor;
        if (!editor) { return; }
        // more logic could be developed for different scenarios when esc was pressed
        if (mode === "combobox") {
            await vscode.commands.executeCommand('workbench.action.focusActiveEditorGroup');
        }
    }

    private updateBadge(count: number) {
        if (this._view) {
            this._view.badge = count > 0 ? { value: count, tooltip: `${count} pending` } : undefined;
        }
    }

    private switchToChat(chatId: string) {
        vscode.commands.executeCommand('workbench.view.extension.refact-toolbox-pane');
        const action = ideSwitchToThread({ chatId });
        this.postMessageToChat(action);
    }

    async handleTaskDone(payload: unknown) {
        this.bindDecisionScope();
        this.decisionNotifications.taskDone(payload);
    }

    private bindDecisionScope() {
        const endpoint = sanitizeEngineBaseUrl(global.rust_binary_blob?.rust_url?.());
        this.decisionNotifications.bind(endpoint ? {
            projectRoot: this.getWorkspaceRoots()[0] ?? "",
            endpointIdentity: endpoint,
        } : undefined);
    }

    async handleAskQuestions(payload: unknown) {
        this.bindDecisionScope();
        this.decisionNotifications.ask(payload);
    }

    private filePathToUri(fileName: string): vscode.Uri | undefined {
        const activeEditor = vscode.window.activeTextEditor;
        const currentActiveEditorPath = activeEditor?.document.uri.scheme === "file"
            ? activeEditor.document.uri.fsPath
            : undefined;
        const filePath = resolveFilePathWithinWorkspace(fileName, this.getWorkspaceRoots(), currentActiveEditorPath);

        if (!filePath) {
            this.warnRejectedFilePath(fileName);
            return undefined;
        }

        return vscode.Uri.file(filePath);
    }

    private warnRejectedFilePath(fileName: string) {
        const message = `Refact skipped file operation outside workspace: ${fileName}`;
        console.warn(message);
        void vscode.window.showWarningMessage(message);
    }

    async startFileAnimation(fileName: string) {
        const editor = vscode.window.activeTextEditor;
        const uri = this.filePathToUri(fileName);
        if (!editor || !uri) { return; }

        const document = await vscode.workspace.openTextDocument(uri);
        await vscode.window.showTextDocument(document);

        const state = estate.state_of_editor(editor, "start_animate for file: " + uri);
        if(!state) {return;}

        await estate.switch_mode(state, estate.Mode.DiffWait);
        const startPosition = new vscode.Position(0, 0);
        if (!document) {return;}
        const endPosition = new vscode.Position(document.lineCount - 1, document.lineAt(document.lineCount - 1).text.length);

        state.showing_diff_for_range = new vscode.Range(startPosition, endPosition);
        animation_start(editor, state);
    }

    async stopFileAnimation(fileName: string) {
        const editor = vscode.window.activeTextEditor;
        const uri = this.filePathToUri(fileName);
        if (!uri) { return; }

        const state = estate.state_of_editor(editor, "stop_animate for file: " + uri);
        if(!state) {return;}

        await estate.switch_mode(state, estate.Mode.Normal);
    }


    private async handleDiffPasteBack(code_block: string) {
        const editor = vscode.window.activeTextEditor;
        if(!editor) { return; }
        const range = editor.selection;
        const startOfLine = new vscode.Position(range.start.line, 0);
        const endOfLine = new vscode.Position(range.start.line + 1, 0);
        const firstLineRange = new vscode.Range(startOfLine, endOfLine);

		return diff_paste_back(
            editor.document,
            firstLineRange,
             code_block
        );

	}


    async handleOpenFile(file: OpenFilePayload) {
        const uri = this.filePathToUri(file.file_path);
        if (!uri) {
            return;
        }
        const document = await vscode.workspace.openTextDocument(uri);

        if(file.line !== undefined) {
            const position = new vscode.Position(file.line ?? 0, 0);
            const editor = await vscode.window.showTextDocument(document);
            const range = new vscode.Range(position, position);
            editor.revealRange(range);
        } else {
            await vscode.window.showTextDocument(document);
        }

        return document;
    }

    getColorTheme(): "light" | "dark" {
        switch(vscode.window.activeColorTheme.kind) {
            case vscode.ColorThemeKind.Light: return "light";
            case vscode.ColorThemeKind.HighContrastLight: return "light";
            default: return "dark";
        }
    }

    sendCurrentProjectInfo() {
        const action = setCurrentProjectInfo(this.getCurrentProjectInfo());
        this.postMessageToChat(action);
    }


    async createInitialState(thread?: ChatThread, tabbed = false): Promise<Partial<InitialState>> {
        const fontSize = vscode.workspace.getConfiguration().get<number>("editor.fontSize") ?? 12;
        const scaling = fontSize < 14 ? "90%" : "100%";
        const activeColorTheme = this.getColorTheme();
        const ast = vscode.workspace.getConfiguration()?.get<boolean>("refactai.ast") ?? false;
        const codegraph = vscode.workspace.getConfiguration()?.get<boolean>("refactai.codegraph") ?? false;
        const rawPort = global.rust_binary_blob?.get_port();
        const port = this.backendLspPort(rawPort);
        const shiftEnterToSubmit = vscode.workspace.getConfiguration()?.get<boolean>("refactai.submitChatWithShiftEnter")?? false;

        const currentActiveWorkspaceName = this.getActiveWorkspace();
        const currentProject = this.getCurrentProjectInfo();

        const backendConfig = this.backendConfig();
        const config: InitialConfig & RefactBackendConfig & { daemonPort?: number } = {
            runtimeVersions: this.runtimeVersionsConfig(),
            daemonPort: global.rust_binary_blob?.daemon_control_port?.(),
            host: "vscode",
            tabbed,
            shiftEnterToSubmit,
            themeProps: {
                accentColor: "gray",
                scaling,
                hasBackground: false,
                appearance: activeColorTheme,
            },
            features: {
                ast,
                codegraph,
                images: true,
                statistics: true,
            },
            lspPort: port,
            ...webviewEndpointConfig(
                backendConfig.backendReady,
                global.rust_binary_blob?.rust_url?.() || undefined,
                global.rust_binary_blob?.browser_url?.() || undefined,
            ),
            currentWorkspaceName: currentActiveWorkspaceName,
            ...backendConfig,
        };

        const state: Partial<InitialState> = {
            current_project: currentProject,
            config,
        };

        const file = this.getActiveFileInfo();
        const snippet = this.getSnippetFromEditor();

        if(snippet && file) {
            state.active_file = file;
            state.selected_snippet = snippet;
        }

        if(thread) {
            const chat: InitialState["chat"] = {
                current_thread_id: thread.id,
                open_thread_ids: [thread.id],
                threads: {
                    [thread.id]: {
                        thread,
                        streaming: false,
                        waiting_for_response: false,
                        prevent_send: true,
                        error: null,
                        queued_items: [],
                        send_immediately: thread.messages.length > 0,
                        attached_images: [],
                        background_agents: {},
                        confirmation: {
                            pause: false,
                            pause_reasons: [],
                            status: { wasInteracted: false, confirmationStatus: false },
                        },
                        snapshot_received: false,
                        attached_text_files: [],
                        task_widget_expanded: false,
                        memory_enrichment_user_touched: false,
                        manual_preview_items: [],
                        manual_preview_ran: false,
                    },
                },
                system_prompt: {},
                tool_use: thread.tool_use ? thread.tool_use : "explore",
                sse_refresh_requested: null,
                stream_version: 0,
            };
            state.chat = chat;
            state.pages = [{name: "login page"}, {name: "history"}, {name: "chat"}];
        }

        return state;
    }

    private async html_main_screen(webview: vscode.Webview, generation: number, chat_thread?: ChatThread)
    {
        // TODO: add send immediately flag for context menu and toolbar
        const extensionUri = this.context.extensionUri;
        const scriptUri = webview.asWebviewUri(
            vscode.Uri.joinPath(extensionUri, "node_modules", "refact-chat-js", "dist", "chat", "index.umd.cjs")
        );

        const styleMainUri = webview.asWebviewUri(
            vscode.Uri.joinPath(extensionUri, "node_modules", "refact-chat-js", "dist", "chat", "style.css")
        );

        const styleOverride = webview.asWebviewUri(
            vscode.Uri.joinPath(extensionUri, "assets", "custom-theme.css")
        );

        const nonce = this.getNonce();
        const initialState = await this.createInitialState(chat_thread);
        let stringifiedInitialState = JSON.stringify(initialState);
        stringifiedInitialState = stringifiedInitialState.replace(/\<\/script>/gi, "</scr\"+\"ipt>");


        return `<!DOCTYPE html>
            <html lang="en" class="light">
            <head>
                <meta charset="UTF-8">
                <!--
                    Use a content security policy to only allow loading images from https or from our extension directory,
                    and only allow scripts that have a specific nonce.
                    TODO: remove  unsafe-inline if posable
                -->
                <meta http-equiv="Content-Security-Policy" content="style-src ${
                  webview.cspSource
                } 'unsafe-inline'; img-src 'self' data: https: http://127.0.0.1:*; script-src 'nonce-${nonce}' 'wasm-unsafe-eval'; worker-src blob:; style-src-attr 'sha256-tQhKwS01F0Bsw/EwspVgMAqfidY8gpn/+DKLIxQ65hg=' 'unsafe-hashes';">
                <meta name="viewport" content="width=device-width, initial-scale=1, minimum-scale=1">

                <title>Refact.ai Chat</title>
                <link href="${styleMainUri}" rel="stylesheet">
                <link href="${styleOverride}" rel="stylesheet">
            </head>
            <body>
                <div id="refact-chat"></div>

                <script nonce="${nonce}">
                (() => {
                    const viewGeneration = ${generation};
                    const acquireApi = window.acquireVsCodeApi;
                    let api;
                    window.acquireVsCodeApi = () => {
                        if (api) return api;
                        const vscode = acquireApi();
                        api = { ...vscode, postMessage: message => {
                            const type = message?.type;
                            vscode.postMessage(type === "${BUS_CONTROL_MESSAGE}" || type === "${BUS_READY_MESSAGE}" || type === "${BUS_DISPOSE_MESSAGE}" || type === "${BUS_CANCEL_OPEN_MESSAGE}"
                                ? { ...message, viewGeneration } : message);
                        } };
                        return api;
                    };
                    window.addEventListener("message", event => {
                        const type = event.data?.type;
                        if ((type === "${BUS_FRAME_MESSAGE}" || type === "${BUS_OPENED_MESSAGE}" || type === "${BUS_ATTACHMENT_MESSAGE}") && event.data.viewGeneration !== viewGeneration) {
                            event.stopImmediatePropagation();
                        }
                    }, true);
                })();
                const initialState = ${stringifiedInitialState};
                window.__INITIAL_STATE__ = initialState;
                window.onload = function() {
                    const root = document.getElementById("refact-chat");
                    // TODO: config no longer needs to passed to the component like this.np
                    RefactChat.render(root, initialState.config);
                }
                </script>
                <script nonce="${nonce}" src="${scriptUri}"></script>
            </body>
            </html>`;
    }

    getNonce() {
        let text = "";
        const possible =
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        for (let i = 0; i < 32; i++) {
            text += possible.charAt(Math.floor(Math.random() * possible.length));
        }
        return text;
    }

    dispose() {
        this._view = undefined;
        this.clearBusRelay();
        this.decisionNotifications.dispose();
        vscode.commands.executeCommand("setContext", "refactai.chat_page", "");
        this._disposables.forEach(d => d.dispose());
    }
}


export default PanelWebview;
