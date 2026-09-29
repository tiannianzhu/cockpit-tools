interface TextPart { text: string }
interface PreviewRecord {
  type: 'event_msg' | 'response_item';
  payload: {
    type: string;
    role?: string;
    message?: string;
    content?: TextPart[];
    item?: { type: string; content: TextPart[] };
    name?: string;
    arguments?: string;
    input?: string;
    output?: string | TextPart[];
  };
}

export interface SessionPreview {
  records: PreviewRecord[];
  truncated: boolean;
}

export interface PreviewMessage {
  role: 'user' | 'assistant' | 'system' | 'tool';
  text: string;
}

const context = /^(?:# AGENTS\.md instructions\b[\s\S]*<\/INSTRUCTIONS>|<(environment_context|user_instructions|turn_aborted|permissions instructions|skill)>[\s\S]*<\/\1>)$/;
const skillMention = /\[(\$[\w.:-]+)\]\((?:\/|[A-Za-z]:[\\/])[^)\r\n]*[\\/]SKILL\.md\)/g;
const content = (parts?: TextPart[]) => parts?.map(part => part.text).join('\n') ?? '';

const appContext = /^<(external_codex_apps_selected_page_part_\d+_of_\d+|external_browser_tabs|recommended_plugins|guardian_context_omission|in-app-browser-context)(?: source="[^"]+")?>/;
const imageStart = /^<image(?: name=\[Image #\d+\](?: path="[^"\n]+")?)?>$/;
const requestHeader = /^(?:# (?:Files (?:mentioned|pasted) by the user|Response annotations|Diff comments|Selected text|Context from my IDE setup|Applications mentioned by the user)|## Referenced (?:chats with Codex|ChatGPT conversation)):\r?\n/;

function isContext(text: string) {
  const tag = appContext.exec(text)?.[1];
  if (tag) {
    const end = '</' + tag + '>';
    return text.endsWith(end) && text.indexOf(end) === text.length - end.length;
  }
  return context.test(text) ||
    /^<external_codex_apps_open_page>\s*\{\s*"page_id"\s*:\s*(?:null|"[^"]*")\s*\}\s*<\/external_codex_apps_open_page>$/.test(text) ||
    /^<heartbeat>\s*<automation_id>[^<]+<\/automation_id>[\s\S]*<\/heartbeat>$/.test(text);
}

// Only unwrap known containers. A malformed or unfamiliar record must remain readable.
function fields(json: string, field: 'answer' | 'text' | 'title' | 'threadId'): string[] | undefined {
  try {
    const parsed = JSON.parse(json);
    const rows = field === 'title' ? [parsed] : parsed;
    if (Array.isArray(rows) && rows.length && rows.every(row => typeof row?.[field] === 'string' && row[field].trim())) {
      return rows.map(row => field === 'text' && typeof row.comment === 'string' ? row.text + '\n' + row.comment : row[field]);
    }
  } catch { /* Keep the original text. */ }
}

function requestText(raw: string, images: number, isZh: boolean) {
  const reply = raw.match(/^<send_user_message_question_reply>([\s\S]+)<\/send_user_message_question_reply>$/);
  const task = raw.match(/^<codex_delegation>\s*<source_thread_id>[^<]+<\/source_thread_id>\s*<input>([\s\S]+)<\/input>\s*<\/codex_delegation>$/);
  let text = reply ? fields(reply[1], 'answer')?.join('\n') ?? raw : task?.[1].trim() || raw;
  const labels: string[] = [];
  const divider = /^## My request(?: for Codex)?:[ \t]*\r?$/m.exec(raw);
  const header = divider && raw.slice(0, divider.index).trim();
  if (divider && header && (requestHeader.test(header) || (header.startsWith('<in-app-browser-context') && isContext(header)))) {
    const request = raw.slice(divider.index + divider[0].length).trim();
    if (header.startsWith('# Files ')) {
      const files = [...header.matchAll(/^## (.+?): (?:\/|[A-Za-z]:[\\/]).*(?:\r?\nImage attachment: true)?/gm)];
      if (!files.length) return raw;
      let count = 0;
      for (const file of files) {
        const name = file[1].replace(/^"(.*)"$/, '$1');
        const clipboard = /^codex-clipboard-[\da-f-]+\.png$/i.test(name);
        if (clipboard || file[0].endsWith('Image attachment: true')) count++;
        if (!clipboard) labels.push('📎 ' + name);
      }
      images = Math.max(images, count);
    } else if (header.startsWith('# Response annotations:')) {
      const data = header.match(/<response-annotations>([\s\S]+)<\/response-annotations>$/);
      const notes = data && fields(data[1], 'text');
      if (!notes) return raw;
      for (const note of notes) labels.push('> ' + note);
    } else if (header.startsWith('# Selected text:')) {
      labels.push(header.slice('# Selected text:'.length).trim());
    } else if (header.startsWith('# Diff comments:')) {
      for (const block of header.split(/^## User Comment \d+\s*$/m).slice(1)) {
        const file = block.match(/^File: (.+)$/m);
        const comment = block.match(/^Comment:([\s\S]+)$/m);
        if (!comment?.[1].trim()) return raw;
        labels.push([file?.[1], comment[1].trim()].filter(Boolean).join('\n'));
      }
      if (!labels.length) return raw;
    } else if (header.startsWith('# Applications mentioned')) {
      for (const app of header.matchAll(/<appshot app="([^"]+)"/g)) labels.push('📎 ' + app[1]);
      if (!labels.length && !header.includes('# In app browser:')) return raw;
    } else if (header.startsWith('# Context from my IDE setup:')) {
      if (!/^## (?:Active file|Open tabs|Active selection of the file):/m.test(header)) return raw;
    }
    if (/^## Referenced chats with Codex:/m.test(header)) {
      const ids = fields(header.match(/^\[\{.*\}\]\r?$/m)?.[0] ?? '', 'threadId');
      if (!ids) return raw;
      labels.push((isZh ? '💬 引用会话 × ' : '💬 Referenced chat × ') + ids.length);
    }
    if (/^## Referenced ChatGPT conversation:/m.test(header)) {
      const title = fields(header.slice(header.lastIndexOf('\n') + 1), 'title')?.[0];
      if (!title) return raw;
      labels.push('💬 ' + title);
    }
    text = request;
  }
  if (images) labels.push((isZh ? '🖼️ 图片 × ' : '🖼️ Image × ') + images);
  return [...labels, text].filter(Boolean).join('\n') || raw;
}

/** Rollouts can echo one message as a response, a legacy event and a completed item. */
export function previewMessages(records: PreviewRecord[], details: boolean, isZh = false): PreviewMessage[] {
  const messages: PreviewMessage[] = [];
  const sources = new Set<string>();
  let previous: PreviewMessage | undefined;
  let previousRaw = '';
  let previousImages = '';
  for (const { payload: p } of records) {
    let role: PreviewMessage['role'];
    let parts: TextPart[];
    if (p.type === 'user_message' || p.type === 'agent_message') {
      role = p.type === 'user_message' ? 'user' : 'assistant';
      parts = [{ text: p.message ?? '' }];
    } else if (p.type === 'item_completed' && p.item) {
      role = p.item.type === 'UserMessage' ? 'user' : 'assistant';
      parts = p.item.content;
    } else if (p.type === 'message') {
      role = p.role === 'user' || p.role === 'assistant' ? p.role : 'system';
      parts = p.content ?? [];
    } else {
      role = 'tool';
      const output = typeof p.output === 'string' ? p.output : content(p.output);
      parts = [{ text: [p.name, p.arguments ?? p.input ?? output].filter(Boolean).join('\n') }];
    }
    let imageKey = '';
    let images = 0;
    if (role === 'user') {
      // Image bytes are omitted by the reader. Only consume paired standalone markers.
      const visible: TextPart[] = [];
      const hidden: TextPart[] = [];
      for (let i = 0; i < parts.length; i++) {
        const part = parts[i].text.trim();
        if (isContext(part)) {
          hidden.push(parts[i]);
        } else if (imageStart.test(part) && parts[i + 1]?.text.trim() === '</image>') {
          images++;
          imageKey += part;
          i++;
        } else {
          visible.push(parts[i]);
        }
      }
      if (details && hidden.length) messages.push({ role: 'system', text: content(hidden).trim() });
      parts = visible;
    }
    const raw = content(parts).trim();
    if (!raw && !images) continue;
    if (role === 'tool' || role === 'system') {
      if (details) messages.push({ role, text: raw });
      continue;
    }
    // Compare before shortening paths or headers. Echoes can omit image markers.
    const text = role === 'user' ? requestText(raw, images, isZh).replace(skillMention, '$1') : raw;
    if (raw && previous?.role === role && previousRaw === raw && !sources.has(p.type) &&
        (!imageKey || !previousImages || previousImages === imageKey)) {
      if (imageKey) {
        previous.text = text;
        previousImages = imageKey;
      }
      sources.add(p.type);
      continue;
    }
    previousRaw = raw;
    previousImages = imageKey;
    sources.clear();
    sources.add(p.type);
    previous = { role, text };
    messages.push(previous);
  }
  return messages;
}
