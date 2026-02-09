use azure_mgmt_web::package_2024_04::models::{Resource, Site};

fn main() {
    let resource = Resource::new("eastus".to_string());
    let site = Site::new(resource);
    println!(
        "✅ Dependency Probe Success: Constructed a Site resource for {:?}",
        site.resource.location
    );
}
