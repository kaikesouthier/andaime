// The header every page starts with: the project's subtitle (with "Sample data" in demo mode),
// the page title, and room on the right for the page's controls.

import { h, setHidden, setText } from '../dom.ts';
import type { Overview } from '../types.ts';

export interface PageHeader {
  readonly el: HTMLElement;
  readonly heading: HTMLHeadingElement;
  readonly right: HTMLElement;
  update(o: Overview): void;
}

export function createPageHeader(title: string, demo: boolean): PageHeader {
  const subtitle = h('span', { class: 'sk' }, 'project · loading the run · run 0');
  const sample = h(
    'span',
    { class: 'sample', title: 'The design mockup’s sample run, not this controller’s data' },
    'Sample data',
  );
  setHidden(sample, !demo);
  const heading = h('h1', { tabindex: -1 }, title);
  const right = h('div', { class: 'hdr-r' });
  const el = h('header', { class: 'hdr' }, h('div', { class: 'hdr-l' }, h('p', { class: 'sub' }, subtitle, ' ', sample), heading), right);
  return {
    el,
    heading,
    right,
    update(o) {
      setText(subtitle, o.project.subtitle);
      setHidden(sample, !(demo || o.demo));
    },
  };
}

export interface LeadHeader {
  readonly el: HTMLElement;
  readonly heading: HTMLHeadingElement;
  readonly right: HTMLElement;
  /** The sentence under the title; a grey block while `loading`. */
  setLead(text: string, loading: boolean): void;
}

/**
 * The header of the Agents and Tasks pages, as the design draws them: the title, then a sentence
 * about the page (with "Sample data" beside the title in demo mode), and the page's buttons.
 */
export function createLeadHeader(title: string, demo: boolean): LeadHeader {
  const sample = h('span', { class: 'sample', title: 'The design mockup’s sample run, not this controller’s data' }, 'Sample data');
  setHidden(sample, !demo);
  const heading = h('h1', { tabindex: -1 }, title);
  const lead = h('p', { class: 'lead skel' }, 'A sentence about the page, as long as the one that will come, loading.');
  const right = h('div', { class: 'hdr-r' });
  const el = h(
    'header',
    { class: 'hdr' },
    h('div', { class: 'hdr-l hdr-lead' }, h('div', { class: 'hdr-t' }, heading, sample), lead),
    right,
  );
  return {
    el,
    heading,
    right,
    setLead(text, loading) {
      el.classList.toggle('busy', loading);
      if (!loading) setText(lead, text);
    },
  };
}
