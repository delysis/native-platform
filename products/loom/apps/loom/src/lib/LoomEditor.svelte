<script lang="ts">
  import { compositionOwnsKey, handleHistoryInput } from './textEditingInteractions';
  import { baseKeymap, setBlockType, toggleMark, wrapIn } from 'prosemirror-commands';
  import { closeHistory, history, redo, undo } from 'prosemirror-history';
  import { keymap } from 'prosemirror-keymap';
  import type { Node as ProseMirrorNode } from 'prosemirror-model';
  import { EditorState, Selection } from 'prosemirror-state';
  import { EditorView } from 'prosemirror-view';
  import { ReferenceDiagnostics, referenceDiagnosticKey, referenceDiagnosticPlugin, visualReferenceDecorations, type ReferenceScope } from './referenceDiagnostics';
  import { onDestroy, onMount } from 'svelte';
  import {
    boundaryKeyKind, textBoundaryDelta, type BoundaryObservation
  } from './completionBoundaryDiagnostics';
  import { removeBeforeUtf8Boundary } from './completionSession';
  import { applyRemoteDocument } from './remoteEditor';
  import { visualTerminalRange, type TerminalSourceRange } from './terminalSelection';
  import { flushMediaObjectDrafts, mediaObjectView } from './mediaObjectView';
  import { objectNavigation } from './objectNavigation';
  import { shaderCodeBlockView } from './shaderCodeBlock';
  import {
    parseVisualMarkdown,
    serializeVisualMarkdown
  } from './markdownSafety';
  import {
    clearGhostText,
    createGhostTextPlugin,
    currentGhostTextPlan,
    dispatchGhostRollback,
    ghostRollbackTextIsExactAtSelection,
    setGhostFanPinned,
    setGhostText,
    visualCaretBoundaryProof,
    visibleGhostWidgetPresentationKey,
    visibleGhostWidgetObservation,
    type GhostTextPresentation,
    type GhostTextPlan,
    type VisualCaretBoundaryFailure,
    visualGhostTextInsertionTransaction,
    visualGhostTextIsFaithfulAtSelection
  } from './ghostText';
  import {
    CLOSED_COMPLETION_LENS,
    reduceCompletionLens,
    type CompletionLensState
  } from './completionLens';
  import {
    nextVisualSuggestionWord,
    type CompletionInsertionAction,
    type SuggestionAlternative
  } from './suggestionInteraction';
  import {
    unavailableVisualCompletionWitness,
    unavailableVisualSelectionWitness,
    type VisualCompletionAccessibilityWitness,
    type VisualSelectionAccessibilityWitness
  } from './completionAccessibility';
  import { allocateCompletionPopupDomIds } from './completionPopup';
  import {
    applyVisualFormat,
    visualFormatState,
    type VisualFormatAction,
    type VisualFormatState
  } from './visualFormatting';
  import { visualMarkdownFenceEnter, visualMarkdownInputRules } from './visualInputRules';
  import { visualListKeymap } from './visualListEditing';
  import {
    STALE_IMAGE_ATTACHMENT_ERROR,
    UNREADABLE_TRANSFER_IMAGE_ERROR,
    UNVERIFIED_DROP_FILE_ERROR,
    imageAttachmentErrorMessage,
    imageFilesFromTransfer,
    transferContainsEphemeralImage,
    transferMayContainImageFile
  } from './attachments';

  const formattingSelectionRestoreMeta = 'loomFormattingSelectionRestore';
  const capturedCaretRestoreMeta = 'loomCapturedCaretRestore';
  const completionPopupDomIds = allocateCompletionPopupDomIds('visual');

  interface GhostPresentationSnapshot {
    label: string;
    readonly: boolean;
    composing: boolean;
    text: string;
    candidateId: string;
    presentationKey: string;
    anchorByteOffset: number | null;
    insertsOnAccept: boolean;
    alternatives: readonly SuggestionAlternative[];
    hidden: boolean;
    unconsumeText: string;
    surfaceKey: string;
    suppressedKey: string;
    optionHeld: boolean;
    lensPinned: boolean;
  }

  export let value = '';
  export let referenceScope: ReferenceScope | null = null;
  const referenceDiagnostics = new ReferenceDiagnostics();
  export let collaborative = false;
  export let label = 'Manuscript editor';
  export let readonly = false;
  export let autofocus = false;
  export let ghostText = '';
  export let ghostCandidateId = '';
  export let ghostPresentationKey = '';
  export let ghostAnchorByteOffset: number | null = null;
  export let ghostInsertsOnAccept = false;
  export let ghostAlternatives: readonly SuggestionAlternative[] = [];
  export let ghostHidden = false;
  export let ghostUnconsumeText = '';
  export let surfaceKey = '';
  /**
   * Claim browser image paste/drop events for the manuscript attachment flow.
   * Embedders with a different drop authority (such as the completion-context
   * pane's native path importer) must opt out so this editor does not swallow
   * an event it cannot commit.
   */
  export let acceptImageAttachments = true;
  export let onImageAttachments: (files: readonly File[]) => Promise<readonly string[]> =
    async () => [];
  export let onImageAttachmentsCommitted: (count: number) => void = () => {};
  export let onImageAttachmentError: (message: string) => void = () => {};
  export let resolveImageAssetUrl: (markdownPath: string) => string | null = () => null;
  export let onChange: (markdown: string) => void = () => {};
  export let onBoundaryObservation: ((observation: BoundaryObservation) => void) | undefined = undefined;
  export let onCompositionChange: (active: boolean) => void = () => {};
  export let onImmediateDocumentMutation: () => void = () => {};
  export let onGhostAccept: (candidateId: string, presentationKey: string) => boolean = () => false;
  export let onGhostInsert: (
    candidateId: string,
    presentationKey: string,
    text: string,
    action: CompletionInsertionAction
  ) => boolean = () => false;
  export let onGhostCycle: (offset: number) => void = () => {};
  export let onGhostUnconsume: (candidateId: string, presentationKey: string, text: string) => boolean = () => false;
  export let onGhostDismiss: (candidateId: string, presentationKey: string) => void = () => {};
  export let onGhostPresentationRejected: (
    candidateId: string,
    presentationKey: string,
    surfaceKey: string,
    anchorByteOffset: number,
    selectionPinned: boolean
  ) => void;
  export let onGhostVisibilityChange: (presentationKey: string) => void = () => {};
  export let onSelectionChange: (
    markdownByteOffset: number | null,
    failure: VisualCaretBoundaryFailure | 'selection_settling' | null,
    diagnostic: string | null
  ) => void = () => {};
  export let onCaretNavigation: () => void = () => {};
  export let onFormatStateChange: (state: VisualFormatState) => void = () => {};
  export let onSelectionAccessibilityChange: (
    witness: VisualSelectionAccessibilityWitness
  ) => void = () => {};
  export let onCompletionAccessibilityChange: (
    witness: VisualCompletionAccessibilityWitness
  ) => void = () => {};

  let mount: HTMLDivElement;
  let scrollViewport: HTMLElement | null = null;
  let view: EditorView | undefined;
  let lastEmitted = value;
  let projectionTimer: number | undefined;
  let localDocumentChanged = false;
  let completionMutationAuthorized = false;
  let composing = false;
  let suppressedGhostKey = '';
  let reportedGhostPresentationKey = '';
  let reportedRejectedPresentationIdentity = '';
  let optionHeld = false;
  let completionLens: CompletionLensState = CLOSED_COMPLETION_LENS;
  let visibilityFrame: number | undefined;
  let ghostSynchronizationFrame: number | undefined;
  let ghostSynchronizationRequiresRender = false;
  let selectionReportTimer: number | undefined;
  let boundaryCacheDocument: ProseMirrorNode | null = null;
  let boundaryCacheCanonical = '';
  let boundaryCacheSelection: Selection | null = null;
  let boundaryCacheStoredMarks: EditorState['storedMarks'] = null;
  let boundaryCacheValue: number | null = null;
  let boundaryCacheFailure: VisualCaretBoundaryFailure | null = null;
  let boundaryCacheDiagnostic: string | null = null;
  let formattingSelectionDocument: ProseMirrorNode | null = null;
  let formattingSelection: Selection | null = null;
  let formattingRestoreFrame: number | undefined;
  let formattingRestoreTimer: number | undefined;
  let formattingRestoreIntentEpoch = 0;
  let formattingRestoreDocument: ProseMirrorNode | null = null;
  let formattingRestoreSelection: Selection | null = null;
  let formattingRestoreDeadline = 0;
  let reportedCompletionAccessibilityIdentity = '';
  let reportedSelectionAccessibilityIdentity = '';
  let retainedRollbackPlan: GhostTextPlan | null = null;
  let rollbackOptionLease = false;
  let rollbackKeyDownHandled = false;
  let lastExactRollbackAt = Number.NEGATIVE_INFINITY;
  let pendingRejectedPresentationIdentity = '';
  let rejectionFrame: number | undefined;
  let selectionAccessibilityEpoch = 0;
  // Input metadata is correlation, not proof of a human/authorized edit. A
  // DOM-observer transaction may have no input event at all. Never log data.
  let boundaryInputSequence = 0;
  let lastBoundaryInput: { sequence: number; at: number; type: string; trusted: boolean; composing: boolean } | null = null;
  let lastBoundaryKey: {
    sequence: number;
    at: number;
    kind: string;
    code: string;
    alt: boolean;
    ctrl: boolean;
    meta: boolean;
    shift: boolean;
    trusted: boolean;
  } | null = null;

  function noteBoundaryInput(event: Event): void {
    if (!onBoundaryObservation) return;
    lastBoundaryInput = {
      sequence: ++boundaryInputSequence, at: Date.now(),
      type: event instanceof InputEvent ? event.inputType.slice(0, 64) : '',
      trusted: event.isTrusted, composing: event instanceof InputEvent && event.isComposing
    };
  }

  function observeVisualBoundary(
    kind: BoundaryObservation['kind'],
    before: string | ProseMirrorNode,
    after: string | ProseMirrorNode,
    facts: BoundaryObservation['facts'],
    incomingSource?: string
  ): void {
    if (!onBoundaryObservation) return;
    let left: string;
    let right: string;
    let documentFacts: BoundaryObservation['facts'] = {};
    try {
      if (typeof before !== 'string' && typeof after !== 'string') {
        const textDelta = textBoundaryDelta(before.textContent, after.textContent);
        documentFacts = {
          document_text_equal: textDelta.equal,
          before_document_text_utf8_bytes: textDelta.before_utf8_bytes,
          after_document_text_utf8_bytes: textDelta.after_utf8_bytes,
          document_text_terminal_space_removed: textDelta.exact_terminal_space_removed
        };
      }
      left = typeof before === 'string' ? before : serializeVisualMarkdown(before);
      right = typeof after === 'string' ? after : serializeVisualMarkdown(after);
    } catch {
      // Diagnostics must not turn an intermediate editor state into an edit
      // failure. The real projection path retains its existing error behavior.
      onBoundaryObservation({ kind, facts: { ...facts, ...documentFacts, serialization_available: false } });
      return;
    }
    onBoundaryObservation({ kind, delta: textBoundaryDelta(left, right), facts: {
      ...facts, ...documentFacts, serialization_available: true,
      ...(incomingSource === undefined ? {} : { incoming_roundtrip_exact: incomingSource === right })
    } });
  }

  function reportCompletionAccessibility(): void {
    const plan = view ? currentGhostTextPlan(view.state) : null;
    const witness: VisualCompletionAccessibilityWitness = {
      available: Boolean(view),
      optionHeld,
      fanVisible: Boolean(plan?.fanVisible),
      lensPinned: completionLens.pinned,
      inlineHidden: Boolean(plan?.hidden),
      inline: view ? visibleGhostWidgetObservation(view) : null,
      selectedCandidateId: plan?.candidateId ?? '',
      selectedPresentationKey: plan?.presentationKey ?? '',
      alternativeCandidateIds: plan?.alternatives.map((item) => item.candidateId) ?? [],
      alternativePresentationKeys: plan?.alternatives.map((item) => item.presentationKey) ?? [],
      alternativeRunIds: plan?.alternatives.map((item) => item.runId ?? '') ?? []
    };
    // Publish glyph evidence and insertion authority from the same DOM read.
    // Layout can settle between independent reads, leaving the parent with a
    // valid glyph witness but an empty (or stale) visibility key.
    const presentationKey = witness.inline?.presentationKey ?? '';
    if (reportedGhostPresentationKey !== presentationKey) {
      reportedGhostPresentationKey = presentationKey;
      onGhostVisibilityChange(presentationKey);
    }
    const identity = JSON.stringify(witness);
    if (identity === reportedCompletionAccessibilityIdentity) return;
    reportedCompletionAccessibilityIdentity = identity;
    onCompletionAccessibilityChange(witness);
  }

  function clearBoundaryCache(): void {
    boundaryCacheDocument = null;
    boundaryCacheCanonical = '';
    boundaryCacheSelection = null;
    boundaryCacheStoredMarks = null;
    boundaryCacheValue = null;
    boundaryCacheFailure = null;
    boundaryCacheDiagnostic = null;
  }

  function selectionBoundaryProof(state: EditorState): {
    byteOffset: number | null;
    failure: VisualCaretBoundaryFailure | null;
    diagnostic: string | null;
  } {
    if (
      boundaryCacheDocument === state.doc &&
      boundaryCacheCanonical === lastEmitted &&
      boundaryCacheSelection === state.selection &&
      boundaryCacheStoredMarks === state.storedMarks
    ) return {
      byteOffset: boundaryCacheValue,
      failure: boundaryCacheFailure,
      diagnostic: boundaryCacheDiagnostic
    };
    const proof = visualCaretBoundaryProof(state, lastEmitted);
    boundaryCacheDocument = state.doc;
    boundaryCacheCanonical = lastEmitted;
    boundaryCacheSelection = state.selection;
    boundaryCacheStoredMarks = state.storedMarks;
    boundaryCacheValue = proof.byteOffset;
    boundaryCacheFailure = proof.failure;
    boundaryCacheDiagnostic = proof.diagnostic;
    return proof;
  }

  function selectionBoundary(state: EditorState): number | null {
    return selectionBoundaryProof(state).byteOffset;
  }

  function exactCompletionRollback(
    _candidateId: string,
    _presentationKey: string,
    anchorByteOffset: number,
    text: string,
    from: number,
    to: number
  ): boolean {
    if (!view || from < 0 || !view.state.selection.empty ||
        to !== view.state.selection.from) return false;
    const expected = removeBeforeUtf8Boundary(lastEmitted, anchorByteOffset, text);
    if (expected === null) return false;
    try {
      return serializeVisualMarkdown(view.state.tr.delete(from, to).doc) === expected;
    } catch {
      return false;
    }
  }

  function reportGhostVisibility(): void {
    // Layout/scroll changes can invalidate glyphs without changing the plan.
    reportCompletionAccessibility();
  }

  function scheduleGhostVisibilityReport(): void {
    if (visibilityFrame !== undefined) window.cancelAnimationFrame(visibilityFrame);
    visibilityFrame = window.requestAnimationFrame(() => {
      visibilityFrame = undefined;
      reportGhostVisibility();
    });
  }

  function currentGhostPresentationSnapshot(): GhostPresentationSnapshot {
    return {
      label,
      readonly,
      composing,
      text: ghostText,
      candidateId: ghostCandidateId,
      presentationKey: ghostPresentationKey,
      anchorByteOffset: ghostAnchorByteOffset,
      insertsOnAccept: ghostInsertsOnAccept,
      alternatives: ghostAlternatives,
      hidden: ghostHidden,
      unconsumeText: ghostUnconsumeText,
      surfaceKey,
      suppressedKey: suppressedGhostKey,
      optionHeld,
      lensPinned: completionLens.pinned
    };
  }

  function synchronizeGhostPresentation(
    snapshot: GhostPresentationSnapshot,
    forceRender = false
  ): void {
    const editorView = view;
    if (!editorView || editorView.isDestroyed) return;
    const attributes = editorAttributes(snapshot.label);
    const previous = typeof editorView.props.attributes === 'function'
      ? undefined : editorView.props.attributes;
    if (
      editorView.editable === snapshot.readonly ||
      Object.keys(attributes).length !== Object.keys(previous ?? {}).length ||
      Object.entries(attributes).some(([key, value]) => previous?.[key] !== value)
    ) {
      // A redundant setProps can restore stale ProseMirror selection before
      // WebKit reports the default caret movement from the preceding key.
      editorView.setProps({ editable: () => !snapshot.readonly, attributes });
    }
    const anchorByteOffset = snapshot.anchorByteOffset;
    const provenAnchorByteOffset = anchorByteOffset ?? -1;
    const exactAnchor = anchorByteOffset !== null &&
      selectionBoundary(editorView.state) === anchorByteOffset;
    const rollbackOnly = snapshot.text === '' && snapshot.unconsumeText !== '';
    const faithful = exactAnchor && (
      rollbackOnly || visualGhostTextIsFaithfulAtSelection(
        editorView.state,
        lastEmitted,
        provenAnchorByteOffset,
        snapshot.text
      )
    );
    const rejectionIdentity = anchorByteOffset === null
      ? ''
      : `${snapshot.presentationKey}\u0000${snapshot.surfaceKey}\u0000${anchorByteOffset}`;
    if (
      !snapshot.readonly &&
      !snapshot.composing &&
      snapshot.candidateId &&
      snapshot.presentationKey &&
      snapshot.surfaceKey &&
      exactAnchor &&
      !faithful &&
      reportedRejectedPresentationIdentity !== rejectionIdentity &&
      pendingRejectedPresentationIdentity !== rejectionIdentity
    ) {
      pendingRejectedPresentationIdentity = rejectionIdentity;
      if (rejectionFrame !== undefined) window.cancelAnimationFrame(rejectionFrame);
      rejectionFrame = window.requestAnimationFrame(() => {
        rejectionFrame = undefined;
        if (pendingRejectedPresentationIdentity !== rejectionIdentity || !view || view.isDestroyed) return;
        pendingRejectedPresentationIdentity = '';
        const current = currentGhostPresentationSnapshot();
        const currentAnchor = current.anchorByteOffset;
        const currentExactAnchor = currentAnchor !== null &&
          selectionBoundary(view.state) === currentAnchor;
        const currentFaithful = currentExactAnchor && (
          (current.text === '' && current.unconsumeText !== '') ||
          visualGhostTextIsFaithfulAtSelection(
            view.state,
            lastEmitted,
            currentAnchor ?? -1,
            current.text
          )
        );
        if (
          current.candidateId !== snapshot.candidateId ||
          current.presentationKey !== snapshot.presentationKey ||
          current.surfaceKey !== snapshot.surfaceKey ||
          currentAnchor !== provenAnchorByteOffset ||
          currentFaithful ||
          reportedRejectedPresentationIdentity === rejectionIdentity
        ) return;
        reportedRejectedPresentationIdentity = rejectionIdentity;
        onGhostPresentationRejected(
          snapshot.candidateId,
          snapshot.presentationKey,
          snapshot.surfaceKey,
          provenAnchorByteOffset,
          current.lensPinned
        );
      });
    }
    const presentation: GhostTextPresentation | null = snapshot.presentationKey &&
      snapshot.surfaceKey &&
      faithful &&
      snapshot.presentationKey !== snapshot.suppressedKey ? {
      active: !snapshot.readonly && !snapshot.composing,
      candidateId: snapshot.candidateId,
      presentationKey: snapshot.presentationKey,
      surfaceKey: snapshot.surfaceKey,
      anchorByteOffset: provenAnchorByteOffset,
      text: snapshot.text,
      insertsOnAccept: snapshot.insertsOnAccept,
      alternatives: snapshot.alternatives,
      hidden: snapshot.hidden || rollbackOnly,
      unconsumeText: snapshot.unconsumeText,
      // Only candidates sharing the exact accepted prefix remain alternatives.
      // Keep the cached remainder visible when just one continuation survives.
      fanVisible: !snapshot.hidden && snapshot.optionHeld && snapshot.alternatives.length > 1,
      fanPinned: !snapshot.hidden && snapshot.lensPinned && snapshot.alternatives.length > 1
    } : null;
    const currentPlan = currentGhostTextPlan(editorView.state);
    const retainExactRollback = !presentation &&
      !snapshot.readonly &&
      !snapshot.composing &&
      snapshot.text === '' &&
      snapshot.unconsumeText !== '' &&
      currentPlan?.text === '' &&
      currentPlan.hidden &&
      currentPlan.candidateId === snapshot.candidateId &&
      currentPlan.presentationKey === snapshot.presentationKey &&
      currentPlan.surfaceKey === snapshot.surfaceKey &&
      currentPlan.unconsumeText === snapshot.unconsumeText &&
      selectionBoundary(editorView.state) === currentPlan.anchorByteOffset &&
      (ghostRollbackTextIsExactAtSelection(editorView.state, currentPlan) ||
        exactCompletionRollback(
          currentPlan.candidateId,
          currentPlan.presentationKey,
          currentPlan.anchorByteOffset,
          currentPlan.unconsumeText,
          editorView.state.selection.from - currentPlan.unconsumeText.length,
          editorView.state.selection.from
        ));
    // Option-down is observed in the window capture phase. During native AX
    // reconciliation the parent caret projection can briefly be unavailable,
    // even though the editor still proves the same scoped rollback bytes at
    // the same caret. Do not erase that one-use authority between Option and
    // ArrowLeft; every identity, byte, and live-selection check above must
    // continue to match. A real caret move, edit, scope change, or revocation
    // still clears the plan synchronously.
    if (!retainExactRollback) setGhostText(editorView, presentation, forceRender);
    else if (forceRender && currentPlan) setGhostText(editorView, {
      ...currentPlan,
      active: true
    }, true);
    const synchronizedPlan = currentGhostTextPlan(editorView.state);
    if (
      rollbackOnly &&
      synchronizedPlan?.unconsumeText === snapshot.unconsumeText &&
      synchronizedPlan.candidateId === snapshot.candidateId &&
      synchronizedPlan.presentationKey === snapshot.presentationKey &&
      synchronizedPlan.surfaceKey === snapshot.surfaceKey
    ) {
      retainedRollbackPlan = synchronizedPlan;
    } else if (
      snapshot.unconsumeText === '' ||
      !retainedRollbackPlan ||
      retainedRollbackPlan.candidateId !== snapshot.candidateId ||
      retainedRollbackPlan.presentationKey !== snapshot.presentationKey ||
      retainedRollbackPlan.surfaceKey !== snapshot.surfaceKey
    ) {
      retainedRollbackPlan = null;
    }
    reportCompletionAccessibility();
    scheduleGhostVisibilityReport();
  }

  function scheduleGhostPresentationSynchronization(forceRender = false): void {
    ghostSynchronizationRequiresRender ||= forceRender;
    if (ghostSynchronizationFrame !== undefined) {
      window.cancelAnimationFrame(ghostSynchronizationFrame);
    }
    ghostSynchronizationFrame = window.requestAnimationFrame(() => {
      ghostSynchronizationFrame = undefined;
      const requiresRender = ghostSynchronizationRequiresRender;
      ghostSynchronizationRequiresRender = false;
      synchronizeGhostPresentation(currentGhostPresentationSnapshot(), requiresRender);
    });
  }

  /**
   * Rebuild an unchanged ProseMirror decoration when the native window wakes.
   * macOS can hide and reactivate a WKWebView without changing the browser
   * document's focus or visibility state, so App's native focus event is the
   * authoritative lifecycle edge for this repair.
   */
  export function refreshGhostPresentation(): boolean {
    if (!view || view.isDestroyed) return false;
    if (ghostSynchronizationFrame !== undefined) {
      window.cancelAnimationFrame(ghostSynchronizationFrame);
      ghostSynchronizationFrame = undefined;
    }
    ghostSynchronizationRequiresRender = false;
    synchronizeGhostPresentation(currentGhostPresentationSnapshot(), true);
    return true;
  }

  function projectDocument(): void {
    if (!view || composing || !localDocumentChanged) return;
    if (projectionTimer !== undefined) {
      window.clearTimeout(projectionTimer);
      projectionTimer = undefined;
    }
    localDocumentChanged = false;
    const previousEmitted = lastEmitted;
    lastEmitted = serializeVisualMarkdown(view.state.doc);
    clearBoundaryCache();
    onBoundaryObservation?.({
      kind: 'visual_projection', delta: textBoundaryDelta(previousEmitted, lastEmitted),
      facts: { focused: view.hasFocus(), from: view.state.selection.from, to: view.state.selection.to }
    });
    onChange(lastEmitted);
    reportSelection(view.state);
  }

  function scheduleProjection(delay = 240): void {
    if (projectionTimer !== undefined) return;
    projectionTimer = window.setTimeout(projectDocument, delay);
  }

  export function flushPending(): boolean {
    if (composing || (view && !flushMediaObjectDrafts(view))) return false;
    projectDocument();
    return true;
  }

  export function caretAtDocumentEnd(): boolean {
    return Boolean(view && !view.isDestroyed && view.state.selection.eq(Selection.atEnd(view.state.doc)));
  }

  export function focusAtDocumentEnd(suppressCaretNavigation = false): boolean {
    if (!view || readonly) return false;
    const end = Selection.atEnd(view.state.doc);
    if (!view.state.selection.eq(end)) {
      const transaction = view.state.tr.setSelection(end);
      if (suppressCaretNavigation) transaction.setMeta(capturedCaretRestoreMeta, true);
      view.dispatch(transaction);
    }
    view.focus();
    return view.hasFocus();
  }

  export function focusPreservingSelection(): boolean {
    if (!view || readonly) return false;
    const currentDocumentLease = Boolean(
      formattingSelection && formattingSelectionDocument === view.state.doc
    );
    if (!view.hasFocus() && !currentDocumentLease) return false;
    if (
      currentDocumentLease &&
      formattingSelection &&
      !view.state.selection.eq(formattingSelection)
    ) {
      view.dispatch(view.state.tr.setSelection(formattingSelection));
    }
    view.focus();
    return view.hasFocus();
  }

  export function focusCurrentSelection(): boolean {
    if (!view || readonly) return false;
    view.focus();
    reportSelection(view.state);
    return view.hasFocus();
  }

  export function insertAttachmentMarkdown(
    markdown: string,
    clientX?: number,
    clientY?: number
  ): boolean {
    if (!view || readonly || composing || !markdown.trim()) return false;
    const position = clientX !== undefined && clientY !== undefined
      ? view.posAtCoords({ left: clientX, top: clientY })
      : null;
    const selection = position
      ? Selection.near(view.state.doc.resolve(position.pos))
      : view.state.selection;
    const attachmentDocument = parse(markdown);
    view.dispatch(view.state.tr.replaceRange(
      selection.from,
      selection.to,
      attachmentDocument.slice(0, attachmentDocument.content.size)
    ));
    projectDocument();
    view.focus();
    return true;
  }

  export function insertTextAtSelection(text: string): boolean {
    if (!view || readonly || composing || !text) return false;
    view.dispatch(view.state.tr.insertText(
      text,
      view.state.selection.from,
      view.state.selection.to
    ));
    projectDocument();
    view.focus();
    return true;
  }

  export function captureTerminalSourceRange(): TerminalSourceRange | null {
    return view && !readonly && !composing ? visualTerminalRange(view.state, lastEmitted) : null;
  }

  export function captureTextInsertionAnchor(openedReference?: Element): {
    surfaceKey: string;
    markdown: string;
    from: number;
    to: number;
    view: EditorView;
    document: ProseMirrorNode;
  } | null {
    if (!view || readonly || composing) return null;
    // Clicking a source places the browser caret inside its label. Derivations
    // from that source belong after the intact reference, not inside its name.
    const afterReference = openedReference && view.dom.contains(openedReference)
      ? view.posAtDOM(openedReference, openedReference.childNodes.length)
      : null;
    return {
      surfaceKey,
      markdown: lastEmitted,
      view,
      document: view.state.doc,
      from: afterReference ?? view.state.selection.from,
      to: afterReference ?? view.state.selection.to
    };
  }

  export function captureAttachmentAnchor(clientX: number, clientY: number) {
    if (!view || readonly || composing) return null;
    const position = view.posAtCoords({ left: clientX, top: clientY });
    const selection = position ? Selection.near(view.state.doc.resolve(position.pos)) : view.state.selection;
    return {
      surfaceKey, markdown: lastEmitted, from: selection.from, to: selection.to,
      view, document: view.state.doc
    };
  }

  export function insertMarkdownAtAnchor(
    anchor: NonNullable<ReturnType<typeof captureTextInsertionAnchor>>, markdown: string
  ): boolean {
    if (!view || readonly || composing || anchor.surfaceKey !== surfaceKey ||
        anchor.markdown !== lastEmitted || anchor.from < 0 || anchor.to < anchor.from ||
        anchor.to > view.state.doc.content.size || view !== anchor.view ||
        view.isDestroyed || !view.state.doc.eq(anchor.document)) return false;
    const imported = parse(markdown);
    view.dispatch(view.state.tr.replaceRange(anchor.from, anchor.to, imported.slice(0, imported.content.size)));
    projectDocument();
    view.focus();
    return true;
  }

  export function replaceTokenBeforeCaret(remove: string, insert: string): boolean {
    if (!view || readonly || composing || !view.hasFocus() || !view.state.selection.empty) return false;
    const end = view.state.selection.from, start = end - remove.length;
    if (start < 0 || view.state.doc.textBetween(start, end, '\n') !== remove) return false;
    view.dispatch(closeHistory(view.state.tr).insertText(insert, start, end));
    projectDocument(); view.focus();
    return true;
  }

  export function insertTextAtAnchor(
    anchor: NonNullable<ReturnType<typeof captureTextInsertionAnchor>>,
    text: string
  ): boolean {
    if (
      !view ||
      readonly ||
      composing ||
      !text ||
      anchor.surfaceKey !== surfaceKey ||
      anchor.markdown !== lastEmitted ||
      anchor.from < 0 ||
      anchor.to < anchor.from ||
      anchor.to > view.state.doc.content.size ||
      view !== anchor.view ||
      view.isDestroyed ||
      !view.state.doc.eq(anchor.document)
    ) return false;
    view.dispatch(view.state.tr.insertText(text, anchor.from, anchor.to));
    projectDocument();
    view.focus();
    return true;
  }

  /** Reassert the current immutable selection without treating it as navigation. */
  export function reconcileCurrentSelection(): boolean {
    if (!view || view.isDestroyed) return false;
    view.dispatch(view.state.tr
      .setSelection(view.state.selection)
      .setMeta('addToHistory', false));
    return true;
  }

  export function captureFormattingSelection(
    focusTransitionFrom: EventTarget | null = null
  ): boolean {
    if (!view || readonly || composing) return false;
    const currentDocumentLease = Boolean(
      formattingSelection && formattingSelectionDocument === view.state.doc
    );
    const exactEditorFocusHandoff = focusTransitionFrom instanceof Node && (
      focusTransitionFrom === view.dom || view.dom.contains(focusTransitionFrom)
    );
    // A palette control may retain a lease after it takes focus, but it must
    // not manufacture one from an arbitrary stale editor selection. Keyboard
    // and macOS Accessibility activation can focus the Aa button before its
    // click handler runs, so admit only the browser-proven direct focus handoff
    // from this exact editor DOM.
    if (!view.hasFocus() && !exactEditorFocusHandoff) return currentDocumentLease;
    formattingSelectionDocument = view.state.doc;
    formattingSelection = view.state.selection;
    return true;
  }

  function cancelFormattingSelectionRestore(): void {
    formattingRestoreIntentEpoch += 1;
    formattingRestoreDocument = null;
    formattingRestoreSelection = null;
    formattingRestoreDeadline = 0;
    if (formattingRestoreFrame !== undefined) {
      window.cancelAnimationFrame(formattingRestoreFrame);
      formattingRestoreFrame = undefined;
    }
    if (formattingRestoreTimer !== undefined) {
      window.clearTimeout(formattingRestoreTimer);
      formattingRestoreTimer = undefined;
    }
  }

  function restoreProtectedFormattingSelection(intentEpoch: number): boolean {
    if (
      formattingRestoreIntentEpoch !== intentEpoch ||
      !view ||
      readonly ||
      composing ||
      performance.now() > formattingRestoreDeadline ||
      view.state.doc !== formattingRestoreDocument ||
      !formattingRestoreSelection
    ) return false;
    // Reassert even when ProseMirror's immutable state already matches.
    // WebKit can reconcile its DOM/Accessibility selection independently
    // after a contenteditable mutation.
    view.dispatch(view.state.tr
      .setSelection(formattingRestoreSelection)
      .setMeta(formattingSelectionRestoreMeta, true));
    view.focus();
    formattingSelectionDocument = view.state.doc;
    formattingSelection = view.state.selection;
    return true;
  }

  function scheduleFormattingSelectionRestore(intentEpoch: number, armLateRepair = false): void {
    if (
      formattingRestoreIntentEpoch !== intentEpoch ||
      formattingRestoreFrame !== undefined
    ) return;
    formattingRestoreFrame = window.requestAnimationFrame(() => {
      if (formattingRestoreIntentEpoch !== intentEpoch) return;
      // Give WebKit one render turn to publish any late contenteditable
      // selection reconciliation before installing the authoritative state.
      formattingRestoreFrame = window.requestAnimationFrame(() => {
        formattingRestoreFrame = undefined;
        if (!restoreProtectedFormattingSelection(intentEpoch) || !armLateRepair) return;
        formattingRestoreTimer = window.setTimeout(() => {
          formattingRestoreTimer = undefined;
          restoreProtectedFormattingSelection(intentEpoch);
        }, 900);
      });
    });
  }

  export function clearFormattingSelection(): void {
    cancelFormattingSelectionRestore();
    formattingSelectionDocument = null;
    formattingSelection = null;
  }

  export function applyFormatting(action: VisualFormatAction, href = ''): boolean {
    if (!view || readonly || composing) return false;
    const currentDocumentLease = Boolean(
      formattingSelection && formattingSelectionDocument === view.state.doc
    );
    if (!view.hasFocus() && !currentDocumentLease) return false;
    if (!focusPreservingSelection()) return false;
    const applied = applyVisualFormat(view.state, action, href, (transaction) => view?.dispatch(transaction));
    if (applied) {
      const formattedView = view;
      const formattedDocument = formattedView.state.doc;
      const formattedSelection = formattedView.state.selection;
      cancelFormattingSelectionRestore();
      formattingSelectionDocument = formattedDocument;
      formattingSelection = formattedSelection;
      formattingRestoreDocument = formattedDocument;
      formattingRestoreSelection = formattedSelection;
      // Keep the immutable command result authoritative through a bounded
      // WebKit/AX reconciliation window. An editor key or pointer intent
      // cancels this lease before its selection transaction is admitted.
      formattingRestoreDeadline = performance.now() + 3_000;
      formattedView.focus();
      onFormatStateChange(visualFormatState(formattedView.state));
      const restoreIntentEpoch = formattingRestoreIntentEpoch;
      scheduleFormattingSelectionRestore(restoreIntentEpoch, true);
    }
    return applied;
  }

  export function formattingDiagnostic(): string {
    if (!view) return 'editor_unavailable';
    const selection = view.state.selection;
    const ancestors: string[] = [];
    for (let depth = 0; depth <= selection.$from.depth; depth += 1) {
      ancestors.push(selection.$from.node(depth).type.name);
    }
    return `${selection.constructor.name}:${selection.from}:${selection.to}:${ancestors.join('>')}`;
  }

  export function acceptGhostWord(requireVisible = true): boolean {
    const result = (reason: string): boolean => {
      onBoundaryObservation?.({ kind: 'visual_shuttle_attempt', facts: {
        result: reason, require_visible: requireVisible, editor_present: Boolean(view),
        focused: view?.hasFocus() ?? false, readonly, composing,
        from: view?.state.selection.from ?? -1, to: view?.state.selection.to ?? -1
      } });
      return reason === 'inserted';
    };
    // Same guards, in the same order. In particular, hidden Shuttle does NOT
    // relax focus, exact-caret or controller authority.
    if (!view) return result('editor_unavailable');
    if (readonly) return result('readonly');
    if (composing) return result('composing');
    if (!view.hasFocus()) return result('editor_unfocused');
    const plan = currentGhostTextPlan(view.state);
    if (!plan) return result('plan_unavailable');
    if (requireVisible && visibleGhostWidgetPresentationKey(view) !== plan.presentationKey) {
      return result('render_unverified');
    }
    if (selectionBoundary(view.state) !== plan.anchorByteOffset) return result('caret_mismatch');
    const word = nextVisualSuggestionWord(plan.text);
    if (!word) return result('word_unavailable');
    const insertion = visualGhostTextInsertionTransaction(
      view.state,
      plan.anchorByteOffset,
      word
    );
    if (!insertion) return result('projection_failed');
    if (!authorizeCompletionInsertion(
      plan.candidateId,
      plan.presentationKey,
      word,
      'shuttle_word'
    )) return result('controller_rejected');
    view.dispatch(insertion);
    return result('inserted');
  }

  export function acceptLoompadText(candidateId: string, presentationKey: string, text: string): boolean {
    if (!view || readonly || composing || !view.hasFocus()) return false;
    const plan = currentGhostTextPlan(view.state);
    if (!plan || plan.candidateId !== candidateId || plan.presentationKey !== presentationKey ||
        !text || !plan.text.startsWith(text) || selectionBoundary(view.state) !== plan.anchorByteOffset) return false;
    const insertion = visualGhostTextInsertionTransaction(
      view.state,
      plan.anchorByteOffset,
      text
    );
    if (!insertion) return false;
    if (!authorizeCompletionInsertion(candidateId, presentationKey, text, 'loompad')) return false;
    view.dispatch(insertion);
    return true;
  }

  function authorizeCompletionInsertion(
    candidateId: string,
    presentationKey: string,
    text: string,
    action: CompletionInsertionAction
  ): boolean {
    const authorized = onGhostInsert(candidateId, presentationKey, text, action);
    if (authorized) {
      completionMutationAuthorized = true;
      // WKWebView can publish a focused AX editor while its first responder is
      // still settling after a fan Return/Tab transaction. Reassert the same
      // editor after the controller projection and decoration teardown have
      // each had a paint; this keeps the immediately following native editing
      // chord on the writing surface without taking focus from a real control.
      window.requestAnimationFrame(() => window.requestAnimationFrame(() => {
        if (!view || view.isDestroyed) return;
        const active = document.activeElement;
        const interactive = active instanceof Element && active.closest(
          'button, input, textarea, select, a[href], [contenteditable="true"]'
        );
        if (!interactive || view.dom.contains(active)) view.focus();
      }));
    }
    return authorized;
  }

  function authorizeCompletionReversal(
    candidateId: string,
    presentationKey: string,
    text: string
  ): boolean {
    const authorized = onGhostUnconsume(candidateId, presentationKey, text);
    if (authorized) {
      completionMutationAuthorized = true;
      rollbackOptionLease = true;
      setOptionHeld(true);
    }
    return authorized;
  }

  function parse(markdown: string): ProseMirrorNode {
    return parseVisualMarkdown(markdown);
  }

  function stateFor(markdown: string): EditorState {
    const doc = parse(markdown);
    const schema = doc.type.schema;
    const paragraph = schema.nodes.paragraph;
    const heading = schema.nodes.heading;
    const blockquote = schema.nodes.blockquote;
    const strong = schema.marks.strong;
    const em = schema.marks.em;
    return EditorState.create({
      doc,
      plugins: [
        referenceDiagnosticPlugin(),
        history(),
        objectNavigation(),
        visualMarkdownInputRules(schema),
        keymap({
          Enter: visualMarkdownFenceEnter,
          'Mod-z': undo,
          'Shift-Mod-z': redo,
          'Mod-y': redo,
          'Mod-b': toggleMark(strong),
          'Mod-i': toggleMark(em),
          'Mod-Alt-0': setBlockType(paragraph),
          'Mod-Alt-1': setBlockType(heading, { level: 1 }),
          'Mod-Alt-2': setBlockType(heading, { level: 2 }),
          'Mod->': wrapIn(blockquote)
        }),
        // An exact visible completion reserves Tab for the following ghost
        // plugin. Otherwise list structure gets first refusal before Loom's
        // ordinary literal-tab fallback.
        visualListKeymap((state, editorView) => {
          const plan = currentGhostTextPlan(state);
          return Boolean(
            plan &&
            editorView &&
            visibleGhostWidgetPresentationKey(editorView) === plan.presentationKey
          );
        }, schema),
        createGhostTextPlugin({
          accept: (candidateId, presentationKey) => onGhostAccept(candidateId, presentationKey),
          insert: authorizeCompletionInsertion,
          unconsume: authorizeCompletionReversal,
          rollbackExact: exactCompletionRollback,
          cycle: onGhostCycle,
          modifier: setOptionHeld,
          navigate: () => {
            retainedRollbackPlan = null;
            onCaretNavigation();
            // Native navigation can leave the caret unchanged (Cmd-Right at
            // line end). Reconcile after the default action even when WebKit
            // emits no selection transaction, so completion can resume.
            scheduleSelectionReport();
          },
          pin: setLensPinned,
          dismiss: (candidateId, presentationKey) => onGhostDismiss(candidateId, presentationKey),
          visible: (presentationKey, expectedSurfaceKey, anchorByteOffset) =>
            Boolean(view) &&
            expectedSurfaceKey === surfaceKey &&
            anchorByteOffset === ghostAnchorByteOffset &&
            selectionBoundary(view!.state) === anchorByteOffset &&
            visibleGhostWidgetPresentationKey(view!) === presentationKey
        }, completionPopupDomIds),
        keymap(baseKeymap)
      ]
    });
  }

  function editorAttributes(currentLabel = label): Record<string, string> {
    const attributes: Record<string, string> = {
      'aria-label': currentLabel,
      class: 'loom-prosemirror',
      role: 'textbox',
      'aria-multiline': 'true',
      autocorrect: 'off',
      autocomplete: 'off',
      spellcheck: 'true'
    };
    const plan = view ? currentGhostTextPlan(view.state) : null;
    const selectedIndex = plan?.fanVisible
      ? plan.alternatives.findIndex(
          (alternative) => alternative.presentationKey === plan.presentationKey
        )
      : -1;
    if (view && plan?.fanVisible && plan.alternatives.length > 1 && selectedIndex >= 0) {
      const fan = view.dom.ownerDocument.getElementById(completionPopupDomIds.listboxId);
      const activeOptionId = completionPopupDomIds.optionId(selectedIndex);
      const activeOption = view.dom.ownerDocument.getElementById(activeOptionId);
      if (fan && activeOption && view.dom.contains(fan) && fan.contains(activeOption)) {
        attributes['aria-controls'] = completionPopupDomIds.listboxId;
        attributes['aria-activedescendant'] = activeOptionId;
      }
    }
    return attributes;
  }

  function imageNodeView(node: ProseMirrorNode, editor: EditorView, getPos: () => number | undefined) {
    const markdownPath = typeof node.attrs.src === 'string' ? node.attrs.src : '';
    const isAudio = markdownPath.startsWith('loom-attachment:') && String(node.attrs.alt).startsWith('Audio:');
    const media = document.createElement(isAudio ? 'audio' : 'img');
    const dom = isAudio ? document.createElement('span') : media;
    if (media instanceof HTMLAudioElement) {
      dom.className = 'inline-audio-card';
      dom.contentEditable = 'false';
      media.controls = true;
      media.preload = 'metadata';
      media.setAttribute('aria-label', node.attrs.alt || 'Play audio');
      const title = typeof node.attrs.title === 'string' ? node.attrs.title : '';
      if (/^loom-waveform:(?:[a-f0-9]{2}){1,256}$/.test(title)) {
        const waveform = document.createElement('span');
        waveform.className = 'audio-waveform';
        waveform.setAttribute('aria-hidden', 'true');
        for (const hex of title.slice('loom-waveform:'.length).match(/../g) ?? []) {
          const bar = document.createElement('i');
          bar.style.height = `${Math.max(5, parseInt(hex, 16) / 255 * 100)}%`;
          waveform.append(bar);
        }
        dom.append(waveform);
      }
      dom.append(media);
    } else {
      media.alt = typeof node.attrs.alt === 'string' ? node.attrs.alt : '';
      if (node.attrs.title) media.title = node.attrs.title;
    }
    let retry: number | undefined;
    let attempts = 0;
    const load = (): void => {
      const resolved = resolveImageAssetUrl(markdownPath);
      if (resolved) media.src = resolved;
    };
    // Newly inserted media becomes readable only after the document save proves
    // membership. Keep that authority boundary and retry briefly after autosave.
    media.onerror = () => {
      if (markdownPath.startsWith('loom-attachment:') && attempts++ < 12) {
        retry = window.setTimeout(load, 250);
      }
    };
    load();
    const object = mediaObjectView(node, editor, getPos, dom, !isAudio);
    return { ...object, destroy: () => { object.destroy?.(); media.onerror = null; window.clearTimeout(retry); } };
  }

  function attachmentSelection(event: DragEvent | ClipboardEvent): Selection | null {
    if (!view) return null;
    if (event instanceof DragEvent) {
      const position = view.posAtCoords({ left: event.clientX, top: event.clientY });
      if (position) return Selection.near(view.state.doc.resolve(position.pos));
    }
    return view.state.selection;
  }

  function handleImageTransfer(event: DragEvent | ClipboardEvent): boolean {
    const transfer = event instanceof ClipboardEvent ? event.clipboardData : event.dataTransfer;
    const files = imageFilesFromTransfer(transfer);
    const ephemeralImage = transferContainsEphemeralImage(transfer);
    const claimedFileDrop = event instanceof DragEvent && transferMayContainImageFile(transfer);
    // Returning true tells ProseMirror not to run its own drop/paste fallback;
    // deliberately leave the DOM event untouched for the embedding pane.
    if (!acceptImageAttachments) {
      return files.length > 0 || ephemeralImage || claimedFileDrop;
    }
    if (files.length === 0 && !ephemeralImage && !claimedFileDrop) return false;
    event.preventDefault();
    event.stopPropagation();
    if (files.length === 0) {
      onImageAttachmentError(
        claimedFileDrop && !ephemeralImage
          ? UNVERIFIED_DROP_FILE_ERROR
          : UNREADABLE_TRANSFER_IMAGE_ERROR
      );
      return true;
    }
    if (!view || readonly || composing) {
      onImageAttachmentError('Images cannot be attached while this editor is unavailable.');
      return true;
    }

    const capturedView = view;
    const capturedDocument = capturedView.state.doc;
    const capturedMarkdown = lastEmitted;
    const capturedSurfaceKey = surfaceKey;
    const capturedSelection = attachmentSelection(event);
    if (!capturedSelection) return true;
    void onImageAttachments(files).then((snippets) => {
      const committedSnippets = snippets.filter((snippet) => snippet.length > 0);
      if (
        !view ||
        view !== capturedView ||
        capturedView.isDestroyed ||
        readonly ||
        composing ||
        surfaceKey !== capturedSurfaceKey ||
        lastEmitted !== capturedMarkdown ||
        !capturedView.state.doc.eq(capturedDocument)
      ) {
        if (committedSnippets.length > 0) {
          onImageAttachmentError(STALE_IMAGE_ATTACHMENT_ERROR);
        }
        return;
      }
      const markdown = committedSnippets.join('\n\n');
      if (!markdown) return;
      const attachmentDocument = parse(markdown);
      capturedView.dispatch(capturedView.state.tr.replaceRange(
        capturedSelection.from,
        capturedSelection.to,
        attachmentDocument.slice(0, attachmentDocument.content.size)
      ));
      // Attachment insertion is already an explicit async user action. Project
      // it to the parent in this turn so the acknowledgement cannot precede the
      // editor's canonical Markdown commit.
      projectDocument();
      onImageAttachmentsCommitted(committedSnippets.length);
    }).catch((error: unknown) => onImageAttachmentError(imageAttachmentErrorMessage(error)));
    return true;
  }

  function handleImageDragOver(event: DragEvent): boolean {
    const claimed = transferMayContainImageFile(event.dataTransfer) ||
      transferContainsEphemeralImage(event.dataTransfer);
    if (!acceptImageAttachments) return claimed;
    if (claimed) event.preventDefault();
    return claimed;
  }

  function reportSelection(state: EditorState): void {
    const proof = selectionBoundaryProof(state);
    onSelectionChange(proof.byteOffset, proof.failure, proof.diagnostic);
    onFormatStateChange(visualFormatState(state));
    const firstVisibleSelection = Selection.atStart(state.doc);
    const lastVisibleSelection = Selection.atEnd(state.doc);
    const witness: VisualSelectionAccessibilityWitness = {
      available: true,
      epoch: selectionAccessibilityEpoch,
      selectionKind: state.selection.constructor.name,
      from: state.selection.from,
      to: state.selection.to,
      empty: state.selection.empty,
      allVisibleText: !state.selection.empty &&
        state.selection.from <= firstVisibleSelection.from &&
        state.selection.to >= lastVisibleSelection.to,
      caretAtEnd: state.selection.empty &&
        state.selection.from === lastVisibleSelection.from,
      caretByteOffset: proof.byteOffset
    };
    const witnessIdentity = JSON.stringify(witness);
    if (witnessIdentity !== reportedSelectionAccessibilityIdentity) {
      reportedSelectionAccessibilityIdentity = witnessIdentity;
      onSelectionAccessibilityChange(witness);
    }
  }

  function invalidateSelectionAccessibility(): void {
    selectionAccessibilityEpoch += 1;
    const witness = unavailableVisualSelectionWitness(selectionAccessibilityEpoch);
    const witnessIdentity = JSON.stringify(witness);
    if (witnessIdentity !== reportedSelectionAccessibilityIdentity) {
      reportedSelectionAccessibilityIdentity = witnessIdentity;
      onSelectionAccessibilityChange(witness);
    }
  }

  function scheduleSelectionReport(delay = 48): void {
    if (selectionReportTimer !== undefined) window.clearTimeout(selectionReportTimer);
    selectionReportTimer = window.setTimeout(() => {
      selectionReportTimer = undefined;
      if (view && !localDocumentChanged && !composing) reportSelection(view.state);
    }, delay);
  }

  function setOptionHeld(held: boolean): void {
    if (optionHeld !== held) optionHeld = held;
    const next = reduceCompletionLens(completionLens, held
      ? { kind: 'option_down', alternativeCount: ghostAlternatives.length }
      : { kind: 'release_option' });
    if (completionLens !== next) completionLens = next;
  }

  function setLensPinned(pinned: boolean): void {
    if (completionLens.pinned === pinned) return;
    completionLens = pinned
      ? { ...completionLens, pinned: ghostAlternatives.length > 1 }
      : { ...completionLens, pinned: false };
    if (view) setGhostFanPinned(view, completionLens.pinned);
  }

  export function hasExactFocus(): boolean {
    return Boolean(view && !view.isDestroyed && view.hasFocus());
  }

  function projectedRollbackPlan(): GhostTextPlan | null {
    if (
      !view ||
      !ghostCandidateId ||
      !ghostPresentationKey ||
      !surfaceKey ||
      ghostAnchorByteOffset === null ||
      !ghostUnconsumeText
    ) return null;
    return {
      candidateId: ghostCandidateId,
      position: view.state.selection.from,
      presentationKey: ghostPresentationKey,
      surfaceKey,
      anchorByteOffset: ghostAnchorByteOffset,
      text: ghostText,
      insertsOnAccept: ghostInsertsOnAccept,
      alternatives: ghostAlternatives,
      hidden: ghostHidden,
      unconsumeText: ghostUnconsumeText,
      fanVisible: false,
      fanPinned: false,
      renderEpoch: 0
    };
  }

  function handleExactRollbackChord(event: KeyboardEvent): boolean {
    if (
      event.key === 'ArrowLeft' &&
      event.altKey &&
      !event.metaKey &&
      !event.ctrlKey &&
      view
    ) {
      const target = event.target;
      const targetElement = target instanceof Element ? target : null;
      const interactiveTarget = targetElement?.closest(
        'button, input, textarea, select, a[href], [contenteditable="true"]'
      );
      const targetsEditor = target === window || target === document ||
        (target instanceof Node && view.dom.contains(target)) ||
        !interactiveTarget;
      if (!targetsEditor) return false;
      const livePlan = currentGhostTextPlan(view.state);
      // A full fan acceptance clears the decoration in the same transaction
      // that inserts its prose. The controller projects the exact rollback
      // authority back on the next Svelte turn, but WebKit can deliver the
      // native key before ProseMirror has rebuilt the hidden decoration. The
      // projected props carry the same scoped identity, byte anchor, and
      // rollback text, so admit them only through the ordinary exact document
      // postimage and controller authorization checks below.
      const plan = livePlan ?? retainedRollbackPlan ?? projectedRollbackPlan();
      observeVisualBoundary('visual_rollback_attempt', view.state.doc, view.state.doc, {
        event_type: event.type,
        trusted: event.isTrusted,
        editor_focused: view.hasFocus(),
        live_plan: livePlan !== null,
        retained_plan: retainedRollbackPlan !== null,
        projected_plan: projectedRollbackPlan() !== null,
        plan_present: plan !== null,
        candidate_matches: plan?.candidateId === ghostCandidateId,
        presentation_matches: plan?.presentationKey === ghostPresentationKey,
        surface_matches: plan?.surfaceKey === surfaceKey,
        rollback_text_matches: plan?.unconsumeText === ghostUnconsumeText
      });
      const rollbackEnd = view.state.selection.from;
      const rollbackStart = plan?.unconsumeText
        ? rollbackEnd - plan.unconsumeText.length
        : -1;
      if (
        plan?.unconsumeText &&
        plan.candidateId === ghostCandidateId &&
        plan.presentationKey === ghostPresentationKey &&
        plan.surfaceKey === surfaceKey &&
        plan.unconsumeText === ghostUnconsumeText &&
        exactCompletionRollback(
          plan.candidateId,
          plan.presentationKey,
          plan.anchorByteOffset,
          plan.unconsumeText,
          rollbackStart,
          rollbackEnd
        ) &&
        authorizeCompletionReversal(plan.candidateId, plan.presentationKey, plan.unconsumeText)
      ) {
        event.preventDefault();
        event.stopImmediatePropagation();
        lastExactRollbackAt = performance.now();
        retainedRollbackPlan = null;
        dispatchGhostRollback(view, plan, rollbackStart, rollbackEnd);
        return true;
      }
    }
    return false;
  }

  export function reverseCompletion(): boolean {
    if (performance.now() - lastExactRollbackAt < 100) return true;
    return handleExactRollbackChord(new KeyboardEvent('keydown', {
      key: 'ArrowLeft',
      altKey: true,
      bubbles: true,
      cancelable: true
    }));
  }

  function handleWindowKeyDown(event: KeyboardEvent): void {
    rollbackKeyDownHandled = handleExactRollbackChord(event);
    if (rollbackKeyDownHandled) return;
    if (!hasExactFocus()) {
      setOptionHeld(false);
      return;
    }
    // Every keydown is a fresh physical-state witness. This recovers from a
    // swallowed Option-up without guessing from the previous event sequence.
    setOptionHeld(
      (event.key === 'Alt' || event.altKey) &&
      !event.metaKey &&
      !event.ctrlKey
    );
  }

  function handleWindowKeyUp(event: KeyboardEvent): void {
    if (
      rollbackKeyDownHandled &&
      event.key === 'ArrowLeft' &&
      event.altKey &&
      !event.metaKey &&
      !event.ctrlKey
    ) {
      rollbackKeyDownHandled = false;
      return;
    }
    rollbackKeyDownHandled = false;
    if (handleExactRollbackChord(event)) return;
    if (!hasExactFocus() || event.key === 'Alt' || !event.altKey) setOptionHeld(false);
  }

  function releaseOptionState(): void {
    rollbackOptionLease = false;
    setOptionHeld(false);
  }

  function releaseOptionStateUnlessRollbackLease(): void {
    if (!rollbackOptionLease) releaseOptionState();
  }

  function handleWindowFocus(): void {
    scheduleGhostPresentationSynchronization(true);
  }

  function handleVisibilityChange(): void {
    releaseOptionState();
    if (document.visibilityState === 'visible') scheduleGhostPresentationSynchronization(true);
  }

  onMount(() => {
    const initialMarkdown = value;
    lastEmitted = initialMarkdown;
    view = new EditorView(mount, {
      state: stateFor(initialMarkdown),
      nodeViews: { image: imageNodeView, code_block: (node, editor, getPos) => shaderCodeBlockView(node, editor, getPos) },
      editable: () => !readonly,
      attributes: editorAttributes(),
      dispatchTransaction(transaction) {
        if (!view) return;
        const previousDocument = view.state.doc;
        const previousSelection = view.state.selection;
        const selectionMoved = transaction.selectionSet &&
          !transaction.selection.eq(previousSelection);
        const completionMutation = transaction.docChanged && completionMutationAuthorized;
        if (transaction.docChanged) completionMutationAuthorized = false;
        const next = view.state.apply(transaction);
        view.updateState(next);
        if (transaction.docChanged) {
          observeVisualBoundary('visual_transaction', previousDocument, next.doc, {
            focused: view.hasFocus(), readonly, composing, completion_authorized: completionMutation,
            before_from: previousSelection.from, before_to: previousSelection.to,
            after_from: next.selection.from, after_to: next.selection.to,
            step_count: transaction.steps.length,
            ui_event: typeof transaction.getMeta('uiEvent') === 'string'
              ? transaction.getMeta('uiEvent').slice(0, 64) : null,
            composition_meta: typeof transaction.getMeta('composition') === 'number'
              ? transaction.getMeta('composition') : null,
            input_sequence: lastBoundaryInput?.sequence ?? null,
            input_at_ms: lastBoundaryInput?.at ?? null,
            input_type: lastBoundaryInput?.type ?? null,
            input_trusted: lastBoundaryInput?.trusted ?? null,
            input_composing: lastBoundaryInput?.composing ?? null,
            key_sequence: lastBoundaryKey?.sequence ?? null,
            key_at_ms: lastBoundaryKey?.at ?? null,
            key_kind: lastBoundaryKey?.kind ?? null,
            key_code: lastBoundaryKey?.code ?? null,
            key_alt: lastBoundaryKey?.alt ?? null,
            key_ctrl: lastBoundaryKey?.ctrl ?? null,
            key_meta: lastBoundaryKey?.meta ?? null,
            key_shift: lastBoundaryKey?.shift ?? null,
            key_trusted: lastBoundaryKey?.trusted ?? null
          });
          invalidateSelectionAccessibility();
          clearFormattingSelection();
          clearBoundaryCache();
          if (selectionReportTimer !== undefined) {
            window.clearTimeout(selectionReportTimer);
            selectionReportTimer = undefined;
          }
          onSelectionChange(null, 'selection_settling', null);
        } else if (transaction.selectionSet) {
          const protectedSelectionDrift = Boolean(
            selectionMoved &&
            transaction.getMeta(formattingSelectionRestoreMeta) !== true &&
            formattingRestoreDocument === next.doc &&
            formattingRestoreSelection &&
            performance.now() <= formattingRestoreDeadline &&
            !next.selection.eq(formattingRestoreSelection)
          );
          // An open formatting palette owns a selection snapshot while its
          // controls have focus. Keep that snapshot synchronized when the
          // editor itself is still focused, including keyboard and AX-driven
          // selection changes that do not emit a pointerdown on the palette.
          if (
            formattingSelection &&
            formattingSelectionDocument === next.doc &&
            view.hasFocus() &&
            !protectedSelectionDrift
          ) {
            formattingSelection = next.selection;
          }
          if (protectedSelectionDrift) {
            scheduleFormattingSelectionRestore(formattingRestoreIntentEpoch);
          }
          if (
            view.hasFocus() &&
            selectionMoved &&
            !protectedSelectionDrift &&
            transaction.getMeta(formattingSelectionRestoreMeta) !== true &&
            transaction.getMeta(capturedCaretRestoreMeta) !== true
          ) onCaretNavigation();
          if (selectionMoved) {
            invalidateSelectionAccessibility();
            onSelectionChange(null, 'selection_settling', null);
            scheduleSelectionReport();
          } else {
            // A same-selection transaction is an explicit reconciliation, not
            // a transient unknown caret. Preserve the exact boundary so the
            // parent cannot briefly de-authorize an otherwise exact session.
            reportSelection(next);
          }
        }
        if (transaction.storedMarksSet) {
          clearBoundaryCache();
          invalidateSelectionAccessibility();
          reportSelection(next);
          scheduleGhostPresentationSynchronization();
        }
        if (transaction.docChanged || transaction.selectionSet || transaction.storedMarksSet) {
          reportGhostVisibility();
        } else {
          scheduleGhostVisibilityReport();
        }
        if (transaction.docChanged) {
          retainedRollbackPlan = null;
          suppressedGhostKey = ghostPresentationKey;
          onImmediateDocumentMutation();
          localDocumentChanged = true;
          if (!composing) {
            // Word stepping is already authorized against the exact visible
            // completion session. Project it into the parent immediately so
            // the next Option-Left/Right event observes the updated anchor and
            // cached remainder instead of falling into the ordinary 240 ms
            // typing debounce.
            if (completionMutation) projectDocument();
            else scheduleProjection();
          }
        }
      },
      handleDOMEvents: {
        beforeinput(_view, event) {
          noteBoundaryInput(event);
          return handleHistoryInput(event, 'prosemirror', readonly,
            () => undo(_view.state, _view.dispatch), () => redo(_view.state, _view.dispatch));
        },
        keydown(_view, event) {
          // Do not enter application/history keymaps while an IME owns this key.
          // Returning handled here suppresses PM command dispatch, not native IME.
          if (compositionOwnsKey(event, composing)) return true;
          if (onBoundaryObservation) lastBoundaryKey = {
            sequence: ++boundaryInputSequence, at: Date.now(),
            kind: boundaryKeyKind(event), code: event.code.slice(0, 64),
            alt: event.altKey, ctrl: event.ctrlKey, meta: event.metaKey,
            shift: event.shiftKey, trusted: event.isTrusted
          };
          // A focused editor key event starts a new interaction epoch. Any
          // delayed WebKit repair belongs to the palette activation that came
          // before it and must never overwrite the resulting navigation.
          cancelFormattingSelectionRestore();
          return false;
        },
        pointerdown() {
          // Cancel before WebKit publishes the pointer-derived selection; the
          // later ProseMirror transaction will refresh the still-open lease.
          cancelFormattingSelectionRestore();
          return false;
        },
        paste(_view, event) {
          return handleImageTransfer(event);
        },
        dragover(_view, event) {
          return handleImageDragOver(event);
        },
        drop(_view, event) {
          return handleImageTransfer(event);
        },
        focus() {
          // Focus acquisition is a new interaction epoch. If Option is still
          // physically held, its next key event will re-establish that fact.
          if (!rollbackOptionLease) releaseOptionState();
          scheduleGhostPresentationSynchronization(true);
          return false;
        },
        blur() {
          // The native Option-Left shortcut can briefly move first-responder
          // status while its exact rollback event crosses into WebKit. Keep
          // that bounded lease until the physical Option-up, page hide, or a
          // pointer interaction ends it.
          releaseOptionStateUnlessRollbackLease();
          scheduleGhostVisibilityReport();
          return false;
        },
        compositionstart() {
          composing = true;
          suppressedGhostKey = ghostPresentationKey;
          if (view) clearGhostText(view);
          onCompositionChange(true);
          return false;
        },
        compositionend() {
          composing = false;
          // A cancelled/no-op IME session must not permanently hide an
          // otherwise exact candidate. A real mutation already invalidated
          // its parent identity, and the exact-boundary proof still gates any
          // transient redisplay before that update arrives.
          suppressedGhostKey = '';
          onCompositionChange(false);
          scheduleProjection(0);
          return false;
        }
      }
    });
    observeVisualBoundary('visual_mount', value, view.state.doc, { focused: view.hasFocus() });
    reportSelection(view.state);
    scrollViewport = mount.closest<HTMLElement>('.editor-pane');
    scheduleGhostPresentationSynchronization();
    window.addEventListener('resize', reportGhostVisibility);
    window.addEventListener('focus', handleWindowFocus);
    window.addEventListener('keydown', handleWindowKeyDown, true);
    window.addEventListener('keyup', handleWindowKeyUp, true);
    window.addEventListener('blur', releaseOptionStateUnlessRollbackLease);
    window.addEventListener('pagehide', releaseOptionState);
    window.addEventListener('pointerdown', releaseOptionState, true);
    document.addEventListener('visibilitychange', handleVisibilityChange);
    scrollViewport?.addEventListener('scroll', reportGhostVisibility, { passive: true });
    if (autofocus) view.focus();
  });

  $: referenceDiagnostics.update(referenceScope, value, (items) => {
    if (view) {
      view.dispatch(view.state.tr.setMeta(referenceDiagnosticKey, visualReferenceDecorations(view.state.doc, value, items)).setMeta('addToHistory', false));
    }
  });
  onDestroy(() => referenceDiagnostics.dispose());

  $: if (view && value !== lastEmitted && !composing && !localDocumentChanged) {
    const incoming = value;
    // The parent replaced the document authority. Neither a captured
    // selection nor a delayed repair from the previous node tree can cross
    // this boundary.
    clearFormattingSelection();
    retainedRollbackPlan = null;
    invalidateSelectionAccessibility();
    lastEmitted = incoming;
    const replacement = stateFor(incoming);
    const next = collaborative ? applyRemoteDocument(view.state, replacement.doc) : replacement;
    observeVisualBoundary('visual_external_value', view.state.doc, next.doc, {
      incoming_utf8_bytes: new TextEncoder().encode(value).byteLength,
      normalization_exact: value === incoming, focused: view.hasFocus()
    }, value);
    view.updateState(next);
    clearBoundaryCache();
    reportSelection(next);
    scheduleGhostVisibilityReport();
  }

  $: if (view) {
    synchronizeGhostPresentation({
      label,
      readonly,
      composing,
      text: ghostText,
      candidateId: ghostCandidateId,
      presentationKey: ghostPresentationKey,
      anchorByteOffset: ghostAnchorByteOffset,
      insertsOnAccept: ghostInsertsOnAccept,
      alternatives: ghostAlternatives,
      hidden: ghostHidden,
      unconsumeText: ghostUnconsumeText,
      surfaceKey,
      suppressedKey: suppressedGhostKey,
      optionHeld,
      lensPinned: completionLens.pinned
    });
  }

  $: if (ghostAlternatives.length < 2 && completionLens !== CLOSED_COMPLETION_LENS) {
    completionLens = reduceCompletionLens(completionLens, {
      kind: 'alternatives_changed',
      alternativeCount: ghostAlternatives.length
    });
    if (view) setGhostFanPinned(view, false);
  }
  $: if (ghostAlternatives.length > 1 && optionHeld && !completionLens.momentary) {
    completionLens = reduceCompletionLens(completionLens, {
      kind: 'option_down',
      alternativeCount: ghostAlternatives.length
    });
  }

  onDestroy(() => {
    clearFormattingSelection();
    if (projectionTimer !== undefined) window.clearTimeout(projectionTimer);
    if (rejectionFrame !== undefined) window.cancelAnimationFrame(rejectionFrame);
    if (visibilityFrame !== undefined) window.cancelAnimationFrame(visibilityFrame);
    if (ghostSynchronizationFrame !== undefined) {
      window.cancelAnimationFrame(ghostSynchronizationFrame);
    }
    if (selectionReportTimer !== undefined) window.clearTimeout(selectionReportTimer);
    if (composing) onCompositionChange(false);
    onSelectionChange(null, 'selection_settling', null);
    if (reportedGhostPresentationKey) onGhostVisibilityChange('');
    onCompletionAccessibilityChange(unavailableVisualCompletionWitness());
    invalidateSelectionAccessibility();
    window.removeEventListener('resize', reportGhostVisibility);
    window.removeEventListener('focus', handleWindowFocus);
    window.removeEventListener('keydown', handleWindowKeyDown, true);
    window.removeEventListener('keyup', handleWindowKeyUp, true);
    window.removeEventListener('blur', releaseOptionStateUnlessRollbackLease);
    window.removeEventListener('pagehide', releaseOptionState);
    window.removeEventListener('pointerdown', releaseOptionState, true);
    document.removeEventListener('visibilitychange', handleVisibilityChange);
    scrollViewport?.removeEventListener('scroll', reportGhostVisibility);
    view?.destroy();
  });
</script>

<div class="loom-editor-shell">
  <div class="editor-mount" bind:this={mount}></div>
</div>

<style>
  :global(.loom-object-menu) { position: fixed; z-index: 1000; padding: 3px; border: 1px solid var(--line, #777); border-radius: 5px; background: var(--paper); box-shadow: 0 3px 12px #0003; }
  :global(.loom-object-menu button) { min-width: 80px; min-height: 28px; text-align: left; padding: 3px 10px; border: 0; border-radius: 3px; color: var(--ink); background: transparent; font-size: 13px; }
  :global(.loom-object-menu button:hover), :global(.loom-object-menu button:focus-visible) { background: var(--chrome-hover); }
  :global(.loom-shader-block.ProseMirror-selectednode) { outline: 2px solid var(--moss); outline-offset: 2px; }
  :global(.loom-shader-block[data-shader-mode="render"]) { width: fit-content; max-width: 100%; }
  :global(.loom-media-object.ProseMirror-selectednode) { outline: 2px solid var(--moss); outline-offset: 2px; }
  :global(.loom-object-source) { width: min(100%, 48em); font: inherit; font-family: ui-monospace, monospace; }
  :global(.loom-object-error) { display: block; color: var(--danger); font-size: 11px; }
</style>
