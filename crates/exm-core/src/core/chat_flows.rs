impl crate::Core {
    /// Host-only chat record service. Gateway adapters must supply authenticated
    /// identities and recheck their original account before every operation.
    /// Chat participation does not authorize project resources or model requests.
    pub fn chat_flows(&self) -> &crate::chat_flow::ChatFlowStore {
        self.store.chat_flows()
    }
}
