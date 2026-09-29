import { createContext, Fragment, useContext, useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { invoke } from '@tauri-apps/api/core';
import { useTranslation } from 'react-i18next';
import { ArrowDownToLine, ArrowUpToLine, ChevronDown, ChevronLeft, ChevronRight, ChevronUp, Search, X } from 'lucide-react';
import Markdown, { RuleType } from 'markdown-to-jsx';
import { useEscCloseTopmost } from '../../hooks/useEscClose';
import { useModalFocusTrap } from '../../hooks/useModalFocusTrap';
import { previewMessages, type SessionPreview, type PreviewMessage } from '../../utils/codexSessionPreview';

export const SessionPreviewHost = createContext<{ serverId: string; name: string } | null>(null);

interface Target {
  sessionId: string;
  title: string;
  locations?: { instanceId?: string; instanceName: string }[];
  familyId?: string;
  archived?: boolean;
}

export function SessionPreviewTitle({ session, trash = false, disabled }: {
  session: Target; trash?: boolean; disabled?: boolean;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const title = session.title || session.sessionId;
  const label = t('codex.sessionManager.preview.open', { title });
  return <>
    <button className="codex-session-row__title" type="button" disabled={disabled}
      title={label} aria-label={label} aria-haspopup="dialog"
      onClick={event => { event.currentTarget.focus(); setOpen(true); }}>{title}</button>
    {open && createPortal(<PreviewDrawer session={session} trash={trash}
      onClose={() => setOpen(false)} />, document.body)}
  </>;
}

// Untrusted transcripts stay inert. Never mount raw HTML, fetch images or launch links.
const markdown = {
  disableParsingRawHTML: true,
  overrides: {
    a: ({ children }: { children?: ReactNode }) => <span>{children}</span>,
    img: ({ alt }: { alt?: string }) => <span>{alt}</span>,
  },
};

export function PreviewText({ message, query }: { message: PreviewMessage; query: string }) {
  const { text, role } = message;
  function highlight(value: string) {
    const offset = query ? value.toLowerCase().indexOf(query) : -1;
    if (offset < 0) return value;
    return <>{value.slice(0, offset)}<mark>{value.slice(offset, offset + query.length)}</mark>{value.slice(offset + query.length)}</>;
  }
  if (role !== 'assistant' || text.length > 64 * 1024) return <div className="session-preview-plain">{highlight(text)}</div>;
  return <Markdown options={!query ? markdown : {
    ...markdown,
    renderRule(next, node, _, state) {
      if (node.type === RuleType.text) return <Fragment key={state.key}>{highlight(node.text)}</Fragment>;
      if (node.type === RuleType.codeInline) return <code key={state.key}>{highlight(node.text)}</code>;
      if (node.type === RuleType.codeBlock) return <pre key={state.key}><code>{highlight(node.text)}</code></pre>;
      return next();
    },
  }}>{text}</Markdown>;
}

const PAGE_SIZE = 40;

function PreviewDrawer({ session, trash, onClose }: { session: Target; trash: boolean; onClose: () => void }) {
  const { t } = useTranslation();
  const host = useContext(SessionPreviewHost);
  const dialog = useRef<HTMLElement>(null);
  const titleId = useId();
  const locations = [...new Map(session.locations?.map(loc => [loc.instanceId, loc])).values()];
  const [instance, setInstance] = useState(locations[0]?.instanceId);
  const [details, setDetails] = useState(false);
  useEscCloseTopmost(true, onClose, dialog);
  useModalFocusTrap(dialog, true);
  const status = trash ? t('codex.sessionManager.restoreModal.title') :
    session.archived ? t('codex.sessionManager.archive.archived') : null;
  return <div className="session-preview-backdrop" onClick={e => { if (e.target === e.currentTarget) onClose(); }}>
    <aside className="session-preview" role="dialog" aria-modal="true" aria-labelledby={titleId}
      ref={dialog} tabIndex={-1}>
      <header>
        <div>
          <div className="session-preview-source">
            <span>{t('codex.sessionManager.preview.readOnly')}</span>
            {status && <span>{status}</span>}
            {locations.length > 1 ? <select aria-label={t('codex.sessionManager.locationPicker.title')}
              value={instance} onChange={event => setInstance(event.target.value)}>
              {locations.map(location => <option key={location.instanceId} value={location.instanceId}>{location.instanceName}</option>)}
            </select> : <span>{host?.name ?? locations[0]?.instanceName}</span>}
          </div>
          <h2 id={titleId} title={session.sessionId}>{session.title || session.sessionId}</h2>
        </div>
        <button type="button" aria-label={t('common.close')} onClick={onClose}><X size={18} /></button>
      </header>
      <Transcript key={JSON.stringify([host?.serverId, session.sessionId, instance, details])}
        sessionId={session.sessionId} serverId={host?.serverId} instanceId={instance}
        trashRootId={trash ? session.familyId ?? session.sessionId : undefined}
        details={details} onDetails={setDetails} />
    </aside>
  </div>;
}

function Transcript({ sessionId, serverId, instanceId, trashRootId, details, onDetails }: {
  sessionId: string; serverId?: string; instanceId?: string; trashRootId?: string;
  details: boolean; onDetails: (details: boolean) => void;
}) {
  const { t, i18n } = useTranslation();
  const isZh = i18n.language.startsWith('zh');
  const [result, setResult] = useState<SessionPreview>();
  const [error, setError] = useState('');
  const [query, setQuery] = useState('');
  const [match, setMatch] = useState(0);
  const [page, setPage] = useState(0);
  const body = useRef<HTMLDivElement>(null);
  const needle = query.trim().toLowerCase();
  const messages = useMemo(() => previewMessages(result?.records ?? [], details, isZh), [result, details, isZh]);
  const hits = useMemo(() => needle ? messages.flatMap(({ text }, i) =>
    text.toLowerCase().includes(needle) ? [i] : []) : [], [messages, needle]);
  const last = Math.max(0, Math.ceil(messages.length / PAGE_SIZE) - 1);
  const start = page * PAGE_SIZE;
  useEffect(() => {
    let active = true;
    invoke<SessionPreview>('codex_preview_session', { sessionId, serverId, instanceId, trashRootId, details })
      .then(data => { if (active) setResult(data); }, cause => { if (active) setError(String(cause)); });
    return () => { active = false; };
  }, [sessionId, serverId, instanceId, trashRootId, details]);
  useEffect(() => {
    if (needle) {
      setMatch(0);
      setPage(Math.floor((hits[0] ?? 0) / PAGE_SIZE));
    }
  }, [needle, hits]);
  useEffect(() => {
    const active = body.current?.querySelector('[aria-current="true"]');
    (active?.querySelector('mark') ?? active)?.scrollIntoView({ block: 'center' });
  }, [match, hits, page]);
  function find(delta: number) {
    if (!hits.length) return;
    const next = (match + delta + hits.length) % hits.length;
    setMatch(next);
    setPage(Math.floor(hits[next] / PAGE_SIZE));
  }
  function jump(target: number, bottom = false) {
    setPage(target);
    requestAnimationFrame(() => {
      if (body.current) body.current.scrollTop = bottom ? body.current.scrollHeight : 0;
    });
  }
  const button = (name: string, icon: ReactNode, action: () => void, disabled = false) => {
    const label = t('codex.sessionManager.preview.' + name);
    return <button type="button" title={label} aria-label={label} onClick={action} disabled={disabled}>{icon}</button>;
  };
  const search = t('codex.sessionManager.preview.search');
  return <>
    <div className="session-preview-toolbar">
      <div className="session-preview-search">
        <Search size={15} />
        <input type="search" value={query} placeholder={search} aria-label={search}
          onChange={event => setQuery(event.target.value)} onKeyDown={event => {
            if (event.key === 'Enter' && !event.nativeEvent.isComposing) find(event.shiftKey ? -1 : 1);
          }} />
        {needle && <>
          <span aria-live="polite">{hits.length ? match + 1 : 0}/{hits.length}</span>
          {button('previous', <ChevronUp size={15} />, () => find(-1), !hits.length)}
          {button('next', <ChevronDown size={15} />, () => find(1), !hits.length)}
        </>}
      </div>
      <label><input type="checkbox" checked={details} onChange={event => onDetails(event.target.checked)} />
        {t('codex.sessionManager.preview.details')}</label>
    </div>
    {result?.truncated && <div className="session-preview-warning" role="status">{t('codex.sessionManager.preview.partial')}</div>}
    <div className="session-preview-body" ref={body} tabIndex={0}>
      {error ? <p role="alert">{error}</p> : !result ? <p role="status">{t('common.loading')}</p> :
        !messages.length ? <p role="status">{t('codex.sessionManager.preview.empty')}</p> :
        messages.slice(start, start + PAGE_SIZE).map((message, i) =>
          <article key={start + i} data-role={message.role} aria-current={hits[match] === start + i}>
            <strong>{t('codex.sessionManager.preview.' + message.role)}</strong>
            <div><PreviewText message={message} query={needle} /></div>
          </article>)}
    </div>
    {messages.length > 0 && <footer>
      <span>{t('codex.sessionManager.preview.range', { from: start + 1, to: Math.min(messages.length, start + PAGE_SIZE), total: messages.length })}</span>
      {button('top', <ArrowUpToLine size={16} />, () => jump(0))}
      {last > 0 && button('prevPage', <ChevronLeft size={16} />, () => jump(page - 1), !page)}
      {last > 0 && button('nextPage', <ChevronRight size={16} />, () => jump(page + 1), page === last)}
      {button('bottom', <ArrowDownToLine size={16} />, () => jump(last, true))}
    </footer>}
  </>;
}
