import type { Directive } from 'vue';

/**
 * `v-focusable` puts an element in the tab order. A scrollable table region
 * must take focus so keyboard users can scroll it (axe's
 * scrollable-region-focusable), and a chart takes focus so its arrow keys
 * read each point. Setting it here keeps one reviewed place for focus on
 * elements that aren't controls.
 */
export const vFocusable: Directive<HTMLElement | SVGElement> = {
  mounted(element) {
    element.tabIndex = 0;
  },
};
