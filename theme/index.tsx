import { Banner, HomeLayout as BasicHomeLayout, Layout as BasicLayout, DocContent } from "@rspress/core/theme-original";
import { useFrontmatter, useSite } from '@rspress/core/runtime';
interface HomeLayoutProps {
    components?: Record<string, React.FC>;
}

const Layout = () => {
    const { site } = useSite();
    const sitePath: string = site.base;
    const prNumber: string = sitePath.substring(sitePath.indexOf("@") + 1, sitePath.lastIndexOf("/"));

    return (
        <BasicLayout
            beforeNav={
                sitePath != "/" ? (
                    <Banner
                    href={`https://forgejo.ellis.link/continuwuation/continuwuity/pulls/${prNumber}`}
                    message={`Documentation preview for PR #${prNumber}`}
                    />
                ) : null
            }
        />
    );
};

function HomeLayout(props: HomeLayoutProps) {
    console.log(props)

    const { frontmatter } = useFrontmatter();

    return (
        <BasicHomeLayout
            beforeFeatures={
                frontmatter.beforeFeatures ? (
                    <section className="custom-section">
                        <div className="rp-container">
                            <div className="custom-cards">
                                {frontmatter.beforeFeatures.map((item: any, index: number) => (
                                    <a key={index} href={item.link} className="custom-card" target="_blank" rel="noopener noreferrer">
                                        <h3>{item.title}</h3>
                                        <p>{item.details}</p>
                                        <span className="custom-card-button">{item.buttonText || 'Learn More'} →</span>
                                    </a>
                                ))}
                            </div>
                        </div>
                    </section>
                ) : <></>
            }
            afterFeatures={
                (frontmatter.doc) ?
                <main className="rp-doc-layout__doc-container">
                    <div className="rp-doc rspress-doc">
                        <DocContent components={props.components} />
                    </div>
                </main>
                : <></>
            }
        />
    );
}
export { HomeLayout, Layout };
export * from "@rspress/core/theme-original";
import "./index.css";
