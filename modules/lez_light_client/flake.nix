{
  description = "LEZ light-client core module (RFP-021): the Ethereum light client on LEZ for any Logos app, with its follower job";

  nixConfig = {
    extra-substituters = [ "https://cache.nix.logos.co/public" ];
    extra-trusted-public-keys = [ "public:l4HrXgL4nw246+LBh2SOJyhz64BoGegOYLheT/iIAPU=" ];
  };

  inputs = {
    # The builder revision the operator module (lez_bridge_operator) builds and runs headless
    # with; it provides the code generator and the logos-rust-sdk source the crate links.
    logos-module-builder.url = "github:logos-co/logos-module-builder/c1572d8fab858151e2547c752a856dc96215c290";
    # The Ethereum side: light-client requests (`lc_request`) through Logos's beacon API module.
    beacon_api_module = {
      url = "github:logos-co/logos-evm-beacon-api-module/5914fdbb53622f6e1cee173d4ff01b9061fdb057";
      inputs.logos-module-builder.follows = "logos-module-builder";
    };
  };

  outputs = inputs@{ self, logos-module-builder, ... }:
    let
      nixpkgs = logos-module-builder.inputs.nixpkgs;
      forAllSystems = f: nixpkgs.lib.genAttrs [ "aarch64-darwin" "aarch64-linux" "x86_64-linux" ] f;
    in {
      packages = forAllSystems (system:
        (logos-module-builder.lib.mkLogosModule {
          src = ./.;
          configFile = ./metadata.json;
          flakeInputs = inputs;
        }).packages.${system});
    };
}
