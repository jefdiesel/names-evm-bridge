{
  description = "Headless Logos Core operator module for the LEZ bridge";
  nixConfig = {
    extra-substituters = [ "https://cache.nix.logos.co/public" ];
    extra-trusted-public-keys = [ "public:l4HrXgL4nw246+LBh2SOJyhz64BoGegOYLheT/iIAPU=" ];
  };
  inputs = {
    logos-module-builder.url = "github:logos-co/logos-module-builder/c1572d8fab858151e2547c752a856dc96215c290";
    eth_rpc_module = {
      url = "github:logos-co/logos-evm-eth-rpc-module/46ff432dbd639350a9b5354f9aa88f133f113a66";
      inputs.logos-module-builder.follows = "logos-module-builder";
    };
  };
  outputs = inputs@{ self, logos-module-builder, ... }:
    let
      nixpkgs = logos-module-builder.inputs.nixpkgs;
      # Mac first (our test machine's builds); the two Linux systems the builder supports as well (one Linux build
      # checks them: docs/OPERATOR.md "Install"). The builder's x86_64-darwin is left out.
      forAllSystems = f: nixpkgs.lib.genAttrs [ "aarch64-darwin" "x86_64-linux" "aarch64-linux" ] f;
    in {
      packages = forAllSystems (system:
        (logos-module-builder.lib.mkLogosModule { src = ./.; configFile = ./metadata.json; flakeInputs = inputs; }).packages.${system});
    };
}
