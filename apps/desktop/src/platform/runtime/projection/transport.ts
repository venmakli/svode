export interface Delivery<Message> {
  copySession?: number;
  connectionId?: number;
  onMessage?: (message: Message) => void;
}

export interface RuntimeClient {
  request<Result, Message = unknown>(
    request: Record<string, unknown>,
    delivery?: Delivery<Message>,
  ): Promise<Result>;
}

export interface DeviceCommands {
  invoke<T>(command: string, params: Record<string, unknown>): Promise<T>;
  importVirtual<T>(
    bytes: Uint8Array,
    metadata: Record<string, unknown>,
  ): Promise<T>;
  repairRequest?<T>(
    operation: string,
    params: Record<string, unknown>,
  ): (() => Promise<T>) | undefined;
  addressesActiveCopy(
    operation: string,
    params: Record<string, unknown>,
  ): boolean;
}
