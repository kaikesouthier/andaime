// The sample's own numbers and findings, read through the schema as the panel reads the
// controller's answers.

import findingsText from '../../demo/findings.jsonl?raw';
import progressJson from '../../demo/progress.json?raw';
import { parseFindings, parseProgress } from '../results-model.ts';
import type { Findings, Progress } from '../results-model.ts';
import { demoFindings } from './findings-demo.ts';

export const PROGRESS: Progress = parseProgress((JSON.parse(progressJson) as { readonly page: unknown }).page);
export const findingsFor = (params: Readonly<Record<string, string>> = {}): Findings => parseFindings(demoFindings(findingsText, new URLSearchParams(params)));
export const FINDINGS: Findings = findingsFor();
