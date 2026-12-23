/** 按查询键隔离的只读请求；同域刷新保留上次成功数据，旧响应不能写回新查询。 */
import { useCallback, useEffect, useRef, useState } from "react";

export function useReadResource<T>(key: string, read: () => Promise<T>, enabled = true) {
  const [state, setState] = useState<{ key: string; data?: T; loading: boolean; error: string | null }>({ key, loading: true, error: null });
  const sequence = useRef(0);
  const mounted = useRef(false);
  // 查询 A→B→A 也必须是不同代际；旧 refresh 闭包不能借同名键重新发起请求。
  const queryRef = useRef({ key, enabled });
  if (queryRef.current.key !== key || queryRef.current.enabled !== enabled) queryRef.current = { key, enabled };
  const query = queryRef.current;
  const reader = useRef(read);
  reader.current = read;
  const refresh = useCallback(async () => {
    if (!mounted.current || queryRef.current !== query || !query.enabled) return;
    const request = ++sequence.current;
    const sameQuery = () => mounted.current && queryRef.current === query;
    const current = () => sameQuery() && request === sequence.current;
    setState((old) => sameQuery() ? { key, data: old.key === key ? old.data : undefined, loading: true, error: null } : old);
    try {
      const data = await reader.current();
      if (current()) setState((old) => sameQuery() ? { key, data, loading: false, error: null } : old);
    } catch (error) {
      if (current()) setState((old) => sameQuery() ? { ...old, loading: false, error: String(error) } : old);
    }
  }, [key, query]);
  useEffect(() => {
    mounted.current = true;
    void refresh();
    return () => { mounted.current = false; ++sequence.current; };
  }, [refresh]);
  return { data: state.key === key ? state.data : undefined, hasData: state.key === key && state.data !== undefined,
    loading: enabled && (state.key !== key || state.loading),
    error: state.key === key ? state.error : null, refresh };
}
