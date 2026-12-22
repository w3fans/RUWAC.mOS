cask "ruwac" do
  version "0.6.28m1"
  sha256 "b4b4b00c39e2c111e4d80d88f3506d60daed39d466d45cd01643d3c418781593"

  url "https://github.com/w3fans/RUWAC.mOS/releases/download/v0.6.28m1/RUWAC-macOS-0.6.28.zip"
  name "RUWAC"
  desc "Manage remote RUWAC terminals and files"
  homepage "https://github.com/w3fans/RUWAC.mOS"

  if ::Version.new(::HOMEBREW_VERSION) >= ::Version.new("6.0.0")
    depends_on macos: :sonoma
  else
    depends_on macos: ">= :sonoma"
  end

  app "RUWAC.app"
end
