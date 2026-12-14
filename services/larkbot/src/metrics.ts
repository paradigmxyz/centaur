/** Lightweight Prometheus text-format metrics registry for larkbot. */
export class LarkbotMetrics {
  private activeLiveRenders = 0;
  private openEventStreams = 0;
  private gatewayConnected = 0;
  private gatewayReconnects = 0;
  private cardkitFallbacks = 0;
  private readonly messages = new Map<string, number>();
  private readonly nativeCards = new Map<string, number>();
  private readonly cardActions = new Map<string, number>();

  incLiveRenders(): void {
    this.activeLiveRenders += 1;
  }

  decLiveRenders(): void {
    this.activeLiveRenders = Math.max(0, this.activeLiveRenders - 1);
  }

  incEventStreams(): void {
    this.openEventStreams += 1;
  }

  decEventStreams(): void {
    this.openEventStreams = Math.max(0, this.openEventStreams - 1);
  }

  setGatewayConnected(connected: boolean): void {
    this.gatewayConnected = connected ? 1 : 0;
  }

  incGatewayReconnects(): void {
    this.gatewayReconnects += 1;
  }

  incCardkitFallbacks(): void {
    this.cardkitFallbacks += 1;
  }

  incMessages(mode: string, outcome: string): void {
    const key = `${mode}\0${outcome}`;
    this.messages.set(key, (this.messages.get(key) ?? 0) + 1);
  }

  incNativeCards(outcome: "sent" | "fallback" | "invalid"): void {
    this.nativeCards.set(outcome, (this.nativeCards.get(outcome) ?? 0) + 1);
  }

  incCardActions(action: string, outcome: string): void {
    const key = `${action}\0${outcome}`;
    this.cardActions.set(key, (this.cardActions.get(key) ?? 0) + 1);
  }

  render(gatewayActiveOverride?: boolean): string {
    const gw =
      gatewayActiveOverride === undefined
        ? this.gatewayConnected
        : gatewayActiveOverride
          ? 1
          : 0;
    const lines: string[] = [
      "# HELP larkbot_active_live_renders Number of in-flight execution renders.",
      "# TYPE larkbot_active_live_renders gauge",
      `larkbot_active_live_renders ${this.activeLiveRenders}`,
      "# HELP larkbot_session_event_streams_open Number of open Centaur SSE event streams.",
      "# TYPE larkbot_session_event_streams_open gauge",
      `larkbot_session_event_streams_open ${this.openEventStreams}`,
      "# HELP larkbot_gateway_connected Whether the Lark WebSocket gateway is active (1=up, 0=down).",
      "# TYPE larkbot_gateway_connected gauge",
      `larkbot_gateway_connected ${gw}`,
      "# HELP larkbot_gateway_reconnects_total Total Lark WebSocket reconnect events.",
      "# TYPE larkbot_gateway_reconnects_total counter",
      `larkbot_gateway_reconnects_total ${this.gatewayReconnects}`,
      "# HELP larkbot_cardkit_fallbacks_total Total CardKit streaming/progress fallbacks.",
      "# TYPE larkbot_cardkit_fallbacks_total counter",
      `larkbot_cardkit_fallbacks_total ${this.cardkitFallbacks}`,
    ];

    if (this.messages.size > 0) {
      lines.push(
        "# HELP larkbot_messages_total Total Lark messages handled by mode and outcome.",
        "# TYPE larkbot_messages_total counter",
      );
      for (const [key, value] of this.messages) {
        const [mode, outcome] = key.split("\0");
        lines.push(
          `larkbot_messages_total{mode="${esc(mode!)}",outcome="${esc(outcome!)}"} ${value}`,
        );
      }
    }

    if (this.nativeCards.size > 0) {
      lines.push(
        "# HELP larkbot_native_cards_sent_total Total native CardKit 2.0 cards processed from lark-card blocks.",
        "# TYPE larkbot_native_cards_sent_total counter",
      );
      for (const [outcome, value] of this.nativeCards) {
        lines.push(
          `larkbot_native_cards_sent_total{outcome="${esc(outcome)}"} ${value}`,
        );
      }
    }

    if (this.cardActions.size > 0) {
      lines.push(
        "# HELP larkbot_card_actions_total Total interactive card button actions handled.",
        "# TYPE larkbot_card_actions_total counter",
      );
      for (const [key, value] of this.cardActions) {
        const [action, outcome] = key.split("\0");
        lines.push(
          `larkbot_card_actions_total{action="${esc(action!)}",outcome="${esc(outcome!)}"} ${value}`,
        );
      }
    }

    return `${lines.join("\n")}\n`;
  }
}

function esc(value: string): string {
  return value.replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\n/g, "\\n");
}
