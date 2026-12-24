{
  description = "LEZ bridge core module (RFP-022): the private Ethereum <-> LEZ bridge for any Logos app";

  nixConfig = {
    extra-substituters = [ "https://cache.nix.logos.co/public" ];
    extra-trusted-public-keys = [ "public:l4HrXgL4nw246+LBh2SOJyhz64BoGegOYLheT/iIAPU=" ];
  };

  inputs = {
    # The builder revision Basecamp 0.3.x locks (the same pin as the Logos Names module),
    # which also provides the code generator and the logos-rust-sdk source the crate links.
    logos-module-builder.url = "github:logos-co/logos-module-builder/de169fd45d7bdf6e28ce1f151b4c34880523ace9";
    # Optional: only its LIDL contract is used at build time (it keeps its own builder). Basecamp
    # loads it beside the bridge when it is installed; the app reads Ethereum through it when
    # Settings names it as the source (eth_source "logos_module").
    eth_rpc_module.url = "github:logos-co/logos-evm-eth-rpc-module/46ff432dbd639350a9b5354f9aa88f133f113a66";
  };

  outputs = inputs@{ logos-module-builder, ... }:
    logos-module-builder.lib.mkLogosModule {
      src = ./.;
      configFile = ./metadata.json;
      flakeInputs = inputs;
    };
}
