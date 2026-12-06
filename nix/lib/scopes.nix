# What differs between the configurations LightNix is used for: where
# packages without a recipe go, and which recipes apply.
{
  nixos = {
    defaultInstall = "environment.systemPackages";
    recipeDir = ../recipes/nixos;
  };
  home = {
    defaultInstall = "home.packages";
    recipeDir = ../recipes/home;
  };
  # A project's development shell installs packages itself, without recipes.
  project = {
    defaultInstall = null;
    recipeDir = null;
  };
}
