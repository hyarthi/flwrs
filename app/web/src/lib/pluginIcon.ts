// The icon a plugin shows when its package has none of its own: the
// built-in node types each their own, any other by its type.

import type { Component } from 'svelte';
import Zap from '@lucide/svelte/icons/zap';
import Shuffle from '@lucide/svelte/icons/shuffle';
import Inbox from '@lucide/svelte/icons/inbox';
import RadioTower from '@lucide/svelte/icons/radio-tower';
import SatelliteDish from '@lucide/svelte/icons/satellite-dish';
import Siren from '@lucide/svelte/icons/siren';

type PluginType = 'SOURCE' | 'TRANSFORM' | 'SINK';

const BUILT_IN: Record<string, Component> = {
  // Publishes what it gets under its broadcast id…
  'flwrs.tunnel-sink': RadioTower,
  // …which tunnel sources pick up.
  'flwrs.tunnel-source': SatelliteDish,
  // Turns its scene's failures into events.
  'flwrs.error-catch': Siren,
};

const BY_TYPE: Record<PluginType, Component> = { SOURCE: Zap, TRANSFORM: Shuffle, SINK: Inbox };

export function pluginIcon(pluginId: string, type: PluginType): Component {
  return BUILT_IN[pluginId] ?? BY_TYPE[type] ?? Shuffle;
}
