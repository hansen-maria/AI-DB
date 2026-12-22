import { ref, computed, type Ref, type ComputedRef } from 'vue'
import { trackForwardToBakta, trackAutoSaveToggle } from '../api/analytics.ts'
import {
  runBaktaAnnotation, resumeBaktaAnnotation,
  loadBaktaState, deleteBaktaState, groupFeaturesByType,
  ingestBaktaResults, buildIngestEntries,
  startServerBaktaRun, waitForServerBaktaRun, summaryFromServerRun,
  type BaktaJobOptions, type BaktaAnnotationSummary, type BaktaPersistedState,
  type IngestResponse, type BaktaProteinFeature, type BaktaWorkflowMode,
  detectSequenceType, PROTEIN_BAKTFOLD_SUPPORTED, PROTEIN_BAKTFOLD_UNSUPPORTED_MESSAGE,
} from '../api/bakta.ts'

/**
 * Encapsulates all Bakta-related state and actions.
 * Re-exports `groupFeaturesByType` and `deleteBaktaState` for use in the
 * results template.
 */
/**
 * localStorage key for the user's "save unmatched-sequence annotations to the
 * AI-DB annotations DB" preference. Opt-OUT: absent/invalid → treated as enabled.
 */
const AUTO_INGEST_STORAGE_KEY = 'aidb-bakta-auto-ingest'

function loadAutoIngestPreference(): boolean {
  try {
    const stored = localStorage.getItem(AUTO_INGEST_STORAGE_KEY)
    // Opt-out: only an explicit "false" turns it off; everything else defaults to on.
    return stored === null ? true : stored !== 'false'
  } catch {
    return true
  }
}

export function useBaktaAnalysis(
    jobId: Ref<string>,
    unmatchedSequences: ComputedRef<any[]>,
    /** False for read-only share-link viewers: they must not run/save/ingest. */
    isOwner: ComputedRef<boolean>,
) {
  // ── State ──────────────────────────────────────────────────────────────────

  const showBaktaPanel       = ref(false)
  const baktaAnalyzing       = ref(false)
  const baktaProgressLabel   = ref('')
  const baktaProgressPercent = ref(0)
  const baktaError           = ref('')
  const baktaResult          = ref<BaktaAnnotationSummary | null>(null)
  const baktaAbortController = ref<AbortController | null>(null)

  // Config form
  const baktaGenus          = ref('')
  const baktaSpecies        = ref('')
  const baktaCompleteGenome = ref(false)

  /**
   * 'bakta' (default) | 'baktfold' – whether to also run Baktfold structural
   * analysis. Baktfold may find additional matches Bakta's sequence-based
   * search misses, but takes considerably longer (for protein input it's a
   * two-step chain on top of the normal Bakta run; for nucleotide input the
   * Bakta API runs it as one combined job, still notably slower than plain Bakta).
   */
  const baktaWorkflowMode = ref<BaktaWorkflowMode>('bakta')

  /**
   * Opt-OUT: whether annotations for unmatched sequences are automatically
   * written back into the AI-DB annotations DB once a Bakta run completes.
   * Defaults to enabled; the user can uncheck it in the UI to opt out.
   * NOTE: only the MD5 hash of the sequence plus the resolved annotation
   * fields (gene, product, EC/GO/COG, …) are ever stored — never the
   * sequence itself.
   */
  const autoIngestAnnotations = ref(loadAutoIngestPreference())

  function setAutoIngestAnnotations(value: boolean) {
    if (value !== autoIngestAnnotations.value) trackAutoSaveToggle(value)
    autoIngestAnnotations.value = value
    try { localStorage.setItem(AUTO_INGEST_STORAGE_KEY, String(value)) } catch { /* ignore */ }
  }

  /**
   * Baktfold is not available for protein input (the Bakta Web API only runs
   * Baktfold on genome JSON). The panel can bind `baktfoldAvailable` to disable
   * the toggle and show `baktfoldUnavailableReason` as a hint.
   */
  const isProteinInput = computed(() => {
    const seqs = unmatchedSequences.value.filter(s => s.sequence)
    return seqs.length > 0 && detectSequenceType(seqs) === 'protein'
  })
  const baktfoldAvailable = computed(() => PROTEIN_BAKTFOLD_SUPPORTED || !isProteinInput.value)
  const baktfoldUnavailableReason = computed(() =>
      baktfoldAvailable.value ? '' : PROTEIN_BAKTFOLD_UNSUPPORTED_MESSAGE,
  )

  function setBaktaWorkflowMode(value: BaktaWorkflowMode) {
    if (value === 'baktfold' && !baktfoldAvailable.value) {
      baktaWorkflowMode.value = 'bakta'
      baktaError.value = PROTEIN_BAKTFOLD_UNSUPPORTED_MESSAGE
      return
    }
    if (baktaError.value === PROTEIN_BAKTFOLD_UNSUPPORTED_MESSAGE) baktaError.value = ''
    baktaWorkflowMode.value = value
  }

  // Ingest state
  const baktaIngesting      = ref(false)
  const baktaIngestResult   = ref<IngestResponse | null>(null)
  const baktaIngestError    = ref('')

  // ── Restore persisted state on job load ────────────────────────────────────

  async function loadExistingState() {
    const persisted = await loadBaktaState(jobId.value)
    if (!persisted) return

    console.log('[Bakta] Persisted state | status:', persisted.status, '| type:', persisted.sequence_type, '| workflow:', persisted.workflow_mode ?? 'bakta')
    showBaktaPanel.value = true
    // Reflect the actual running/finished job's mode in the toggle, so a
    // resumed session doesn't show "Bakta" selected while a Baktfold job
    // (started before navigating away, possibly in an earlier browser tab)
    // is actually what's in flight or completed.
    baktaWorkflowMode.value = persisted.workflow_mode ?? 'bakta'

    if (persisted.origin === 'server') {
      restoreServerRun(persisted)
      return
    }

    if (persisted.status === 'SUCCESSFUL') {
      baktaProgressPercent.value = 100
      baktaProgressLabel.value   = 'Done'
      baktaAnalyzing.value       = true
      baktaAbortController.value = new AbortController()

      resumeBaktaAnnotation(jobId.value, persisted, () => {}, baktaAbortController.value.signal)
          .then(summary => {
            baktaResult.value = summary
            console.log('[Bakta] Restored completed result with fresh URLs')
            if (isOwner.value && autoIngestAnnotations.value && !baktaIngestResult.value) {
              ingestBaktaAnnotations()
            }
          })
          .catch(e => {
            baktaError.value = e instanceof Error ? e.message : 'Failed to restore Bakta results.'
          })
          .finally(() => {
            baktaAnalyzing.value       = false
            baktaAbortController.value = null
          })
      return
    }

    if (persisted.status === 'ERROR') {
      const unsupportedBaktfold = persisted.sequence_type === 'protein'
          && persisted.workflow_mode === 'baktfold' && !PROTEIN_BAKTFOLD_SUPPORTED
      baktaError.value = unsupportedBaktfold
          ? `Bakta job previously ended with status: ERROR. ${PROTEIN_BAKTFOLD_UNSUPPORTED_MESSAGE}`
          : 'Bakta job previously ended with status: ERROR'
      if (unsupportedBaktfold) baktaWorkflowMode.value = 'bakta'
      baktaProgressPercent.value = persisted.progress_percent
      baktaProgressLabel.value   = persisted.progress_label
      return
    }

    // Still running. Resuming persists progress (owner-only), so viewers of a
    // shared job only see the last known state.
    if (!isOwner.value) {
      baktaProgressPercent.value = persisted.progress_percent
      baktaProgressLabel.value   = persisted.progress_label + ' (running – owner view only)'
      return
    }

    // Still running – resume polling in background
    baktaProgressPercent.value = persisted.progress_percent
    baktaProgressLabel.value   = persisted.progress_label + ' (resuming…)'
    baktaAnalyzing.value       = true
    baktaError.value           = ''
    baktaAbortController.value = new AbortController()

    console.log('[Bakta] Resuming background polling…')

    resumeBaktaAnnotation(
        jobId.value,
        persisted,
        (stage, pct) => { baktaProgressLabel.value = stage; baktaProgressPercent.value = pct },
        baktaAbortController.value.signal,
    )
        .then(summary => {
          baktaResult.value = summary
          if (isOwner.value && autoIngestAnnotations.value && !baktaIngestResult.value) {
            ingestBaktaAnnotations()
          }
        })
        .catch(e => {
          baktaError.value = e instanceof Error && e.message === 'Aborted'
              ? 'Analysis cancelled.'
              : (e instanceof Error ? e.message : 'Bakta analysis failed.')
        })
        .finally(() => {
          baktaAnalyzing.value       = false
          baktaAbortController.value = null
        })
  }

  // ── Server-side runs (protein input) ───────────────────────────────────────

  /** Shows a finished server run (its annotations were added by the server). */
  function showServerResult(state: BaktaPersistedState) {
    baktaResult.value         = summaryFromServerRun(state)
    baktaIngestResult.value   = state.ingest ?? null
    baktaProgressPercent.value = 100
    baktaProgressLabel.value  = state.progress_label || 'Done'
  }

  /** Follows a server run until it has finished. Anyone with the job link may
   *  watch; the run itself continues on the server either way. */
  async function followServerRun() {
    baktaAnalyzing.value       = true
    baktaError.value           = ''
    baktaAbortController.value = new AbortController()
    try {
      const finished = await waitForServerBaktaRun(
          jobId.value,
          (stage, pct) => { baktaProgressLabel.value = stage; baktaProgressPercent.value = pct },
          baktaAbortController.value.signal,
      )
      showServerResult(finished)
    } catch (e) {
      baktaError.value = e instanceof Error && e.message === 'Aborted'
          ? 'Stopped following the run – it continues on the server. Reload the page to see its progress.'
          : (e instanceof Error ? e.message : 'Bakta analysis failed.')
    } finally {
      baktaAnalyzing.value       = false
      baktaAbortController.value = null
    }
  }

  function restoreServerRun(persisted: BaktaPersistedState) {
    if (persisted.status === 'SUCCESSFUL') {
      showServerResult(persisted)
      return
    }
    if (persisted.status === 'ERROR') {
      baktaError.value = persisted.error_message || 'Bakta job previously ended with status: ERROR'
      baktaProgressPercent.value = persisted.progress_percent
      baktaProgressLabel.value   = persisted.progress_label
      return
    }
    baktaProgressPercent.value = persisted.progress_percent
    baktaProgressLabel.value   = persisted.progress_label
    followServerRun()
  }

  /** Protein input: the AI-DB server runs Bakta (and adds the annotations). */
  async function runOnServer(sequences: any[]) {
    baktaAnalyzing.value       = true
    baktaError.value           = ''
    baktaResult.value          = null
    baktaIngestResult.value    = null
    baktaProgressPercent.value = 0
    baktaProgressLabel.value   = 'Starting…'
    try {
      const started = await startServerBaktaRun(jobId.value, {
        workflow:   baktaWorkflowMode.value,
        // The view adds the AI-DB annotations DB matches when re-checking is on
        recheck:    sequences.some(s => s.annotation_source === 'aidb_db'),
        contribute: autoIngestAnnotations.value,
      })
      baktaProgressLabel.value   = started.progress_label
      baktaProgressPercent.value = started.progress_percent
    } catch (e) {
      baktaError.value           = e instanceof Error ? e.message : 'Starting Bakta failed.'
      baktaAnalyzing.value       = false
      baktaAbortController.value = null
      return
    }
    await followServerRun()
  }

  // ── Run annotation ─────────────────────────────────────────────────────────

  async function analyzeWithBakta() {
    if (!isOwner.value) {
      baktaError.value = 'Only the owner of this job can run annotations (shared jobs are read-only).'
      return
    }
    const sequences = unmatchedSequences.value.filter(s => s.sequence)
    if (!sequences.length) return

    if (baktaWorkflowMode.value === 'baktfold' && !baktfoldAvailable.value) {
      baktaWorkflowMode.value = 'bakta'
      baktaError.value = PROTEIN_BAKTFOLD_UNSUPPORTED_MESSAGE
      return
    }

    baktaAnalyzing.value       = true
    baktaError.value           = ''
    baktaResult.value          = null
    baktaProgressPercent.value = 0
    baktaProgressLabel.value   = 'Starting…'
    baktaAbortController.value = new AbortController()

    const config: BaktaJobOptions = { completeGenome: baktaCompleteGenome.value }
    if (baktaGenus.value.trim())   config.genus   = baktaGenus.value.trim()
    if (baktaSpecies.value.trim()) config.species = baktaSpecies.value.trim()

    trackForwardToBakta(baktaWorkflowMode.value, sequences.length, autoIngestAnnotations.value)

    // Protein input runs on the AI-DB server; nucleotide input still in the browser
    if (detectSequenceType(sequences) === 'protein') {
      await runOnServer(sequences)
      return
    }

    try {
      baktaResult.value = await runBaktaAnnotation(
          sequences.map(s => ({ id: s.id, sequence: s.sequence })),
          config,
          (stage, pct) => { baktaProgressLabel.value = stage; baktaProgressPercent.value = pct },
          baktaAbortController.value.signal,
          jobId.value,
          baktaWorkflowMode.value,
      )
      if (autoIngestAnnotations.value) {
        await ingestBaktaAnnotations()
      }
    } catch (e) {
      baktaError.value = e instanceof Error && e.message === 'Aborted'
          ? 'Analysis cancelled.'
          : (e instanceof Error ? e.message : 'Bakta analysis failed.')
    } finally {
      baktaAnalyzing.value       = false
      baktaAbortController.value = null
    }
  }

  // ── Ingest results into AI-DB DB ───────────────────────────────────────────

  async function ingestBaktaAnnotations() {
    if (!baktaResult.value || baktaIngesting.value) return
    if (!isOwner.value) {
      baktaIngestError.value = 'Only the owner of this job can save annotations (shared jobs are read-only).'
      return
    }

    baktaIngesting.value    = true
    baktaIngestError.value  = ''
    baktaIngestResult.value = null

    try {
      let features   = (baktaResult.value.features as unknown as BaktaProteinFeature[]) ?? []
      const cached   = features.length
      const total    = baktaResult.value.featureCount ?? cached

      if (total > cached) {
        const jsonUrl = baktaResult.value.resultFilesProtein?.json ?? baktaResult.value.resultFilesNucleotide?.JSON
        if (jsonUrl) {
          try {
            const resp = await fetch(jsonUrl)
            if (resp.ok) {
              const full = await resp.json()
              features   = (full.features ?? features) as BaktaProteinFeature[]
              console.log(`[AI-DB Ingest] Fetched full JSON: ${features.length} features (cached: ${cached})`)
            }
          } catch {
            console.warn('[AI-DB Ingest] Could not fetch full JSON from S3, using cache')
          }
        }
      }

      if (!features.length)       { baktaIngestError.value = 'No features available to ingest.'; return }
      const entries = buildIngestEntries(features, {
        workflowMode: baktaResult.value.workflowMode ?? baktaWorkflowMode.value,
      })
      if (!entries.length)        { baktaIngestError.value = 'No CDS features with aa_hexdigest found.'; return }

      baktaIngestResult.value = await ingestBaktaResults(jobId.value, entries)
      console.log('[AI-DB Ingest] Result:', baktaIngestResult.value)
    } catch (e) {
      baktaIngestError.value = e instanceof Error ? e.message : 'Ingest failed.'
    } finally {
      baktaIngesting.value = false
    }
  }

  function resetBakta() {
    if (!isOwner.value) return
    deleteBaktaState(jobId.value)
    baktaResult.value      = null
    baktaError.value       = ''
    baktaIngestResult.value = null
  }

  return {
    // State
    showBaktaPanel, baktaAnalyzing, baktaProgressLabel, baktaProgressPercent,
    baktaError, baktaResult, baktaAbortController,
    baktaGenus, baktaSpecies, baktaCompleteGenome,
    baktaWorkflowMode,
    baktfoldAvailable, baktfoldUnavailableReason,
    autoIngestAnnotations,
    baktaIngesting, baktaIngestResult, baktaIngestError,
    // Re-exported helpers needed by the template
    groupFeaturesByType,
    // Actions
    loadExistingState,
    analyzeWithBakta,
    ingestBaktaAnnotations,
    setAutoIngestAnnotations,
    setBaktaWorkflowMode,
    resetBakta,
  }
}
