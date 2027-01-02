// Structural two-pane split view for wide windows (>= 820 px).
// One parent grid owns four shared row tracks (title, tools, label, body) and both panes use
// `grid-template-rows: subgrid`, so baselines and tops align structurally across every tab.

import { html } from '../vendor/preact-htm.js';
import { parseRoute, scrollPlace } from '../lib/route.js';
import { PaneName } from './file-name.js';
import { ScrollContainer } from './scroll-container.js';

export function SplitView({
  leftTitle,
  leftFact = null,
  leftTools = null,
  leftLabel = null,
  leftLabelFact = null,
  leftBody = null,
  onLeftRefresh = null,
  leftBodyRef = null,

  rightTitle = null,
  rightFact = null,
  rightActions = null,
  rightTools = null,
  rightLabel = null,
  rightLabelFact = null,
  rightBody = null,
  rightEmpty = null,
  onRightRefresh = null,
  rightBodyRef = null,
}) {
  const isEmptyRight = Boolean(rightEmpty);
  const route = parseRoute(window.location.hash);
  // The list is the screen a phone shows alone, so both keep one position. Beside it stands the first
  // of its items until one is chosen. Folders keep their own.
  const listPlace = scrollPlace(
    route.allTools ? { section: 'actions', allTools: true } : { section: route.section === 'actions' ? 'machines' : route.section },
  );
  const place = scrollPlace(route);
  const detailPlace = place !== listPlace ? place : route.section === 'files' ? null : `first:${place}`;

  return html`
    <div class="split">
      <section class="split-pane split-left">
        <div class="split-row split-title" data-tauri-drag-region>
          <h1 class="pane-title" data-tauri-drag-region>
            ${typeof leftTitle === 'string'
              ? html`<span class="pane-title-text" data-tauri-drag-region>${leftTitle}</span>`
              : leftTitle}
          </h1>
          ${leftFact ? html`<span class="split-fact">${leftFact}</span>` : null}
        </div>
        <div class="split-row split-tools">${leftTools || null}</div>
        <div class="split-row split-label">
          ${leftLabel
            ? typeof leftLabel === 'string'
              ? html`<span class="split-label-text">${leftLabel}</span>`
              : leftLabel
            : null}
          ${leftLabelFact
            ? typeof leftLabelFact === 'string'
              ? html`<span class="split-label-fact">${leftLabelFact}</span>`
              : leftLabelFact
            : null}
        </div>
        <${ScrollContainer}
          as="div"
          className="split-row split-body"
          containerRef=${leftBodyRef}
          place=${listPlace}
          onRefresh=${onLeftRefresh}
        >
          ${leftBody}
        <//>
      </section>

      <section class="split-pane split-right">
        <div class="split-row split-title" data-tauri-drag-region aria-hidden=${isEmptyRight ? 'true' : undefined}>
          ${!isEmptyRight && rightTitle
            ? html`
                <h2 class="pane-title" data-tauri-drag-region>
                  ${typeof rightTitle === 'string'
                    ? html`<${PaneName} name=${rightTitle} lines=${rightFact ? 1 : 2} />`
                    : rightTitle}
                </h2>
              `
            : null}
          ${!isEmptyRight && rightFact
            ? typeof rightFact === 'string'
              ? html`<span class="split-fact">${rightFact}</span>`
              : rightFact
            : null}
          ${!isEmptyRight && rightActions ? html`<div class="split-actions">${rightActions}</div>` : null}
        </div>
        <div class="split-row split-tools" aria-hidden=${isEmptyRight ? 'true' : undefined}>
          ${!isEmptyRight ? rightTools || null : null}
        </div>
        <div class="split-row split-label" aria-hidden=${isEmptyRight ? 'true' : undefined}>
          ${!isEmptyRight && rightLabel
            ? typeof rightLabel === 'string'
              ? html`<span class="split-label-text">${rightLabel}</span>`
              : rightLabel
            : null}
          ${!isEmptyRight && rightLabelFact
            ? typeof rightLabelFact === 'string'
              ? html`<span class="split-label-fact">${rightLabelFact}</span>`
              : rightLabelFact
            : null}
        </div>
        ${isEmptyRight
          ? html`
              <div class="split-row split-body split-body-empty">
                <p class="split-empty">${rightEmpty}</p>
              </div>
            `
          : html`
              <${ScrollContainer}
                as="div"
                className="split-row split-body"
                containerRef=${rightBodyRef}
                place=${detailPlace}
                onRefresh=${onRightRefresh}
              >
                ${rightBody}
              <//>
            `}
      </section>
    </div>
  `;
}
